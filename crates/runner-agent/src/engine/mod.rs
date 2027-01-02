//! The container engine as the node runtime uses it (spec 026 / H05 decision 1): one trait, a
//! Docker Engine provider (Podman speaks the same API on its compatible socket) and an in-memory
//! fake for tests and the conformance suite.
//!
//! The trait lists every object, managed or not: what to act on is the reconcile's decision
//! ([`crate::workloads`]), so "never touch unlabelled objects" (decision 4, A-H05-6) is tested
//! in one place against an engine that holds the user's own containers too.

pub mod docker;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::runtime::{Limits, ProbeSpec, Restart, RuntimeSpec};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The environment variable the conformance image reads, and what the fake engine plays from
/// it (spec 024's conformance contract).
pub const BEHAVIOR_ENV: &str = "EVER_CONFORMANCE_BEHAVIOR";

/// One line of a container's log, as the engine keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineLog {
    /// When (nanoseconds since the epoch).
    pub at_ns: u64,
    /// Written to standard error.
    pub stderr: bool,
    /// The text, without its line ending.
    pub text: String,
}

/// Nanoseconds since the epoch of an RFC 3339 UTC timestamp (`2026-11-14T09:44:07.248967123Z`),
/// as the engine writes them.
#[must_use]
pub fn parse_timestamp(ts: &str) -> Option<u64> {
    let ts = ts.strip_suffix('Z')?;
    let (date, time) = ts.split_once('T')?;
    let mut d = date.split('-');
    let (y, m, day): (i64, i64, i64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let mut t = hms.split(':');
    let (hh, mm, ss): (i64, i64, i64) = (
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
    );
    let digits: String = frac.chars().take(9).collect();
    let nanos: i64 = format!("{digits:0<9}").parse().ok()?;
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hh * 3600 + mm * 60 + ss;
    u64::try_from(secs * 1_000_000_000 + nanos).ok()
}

/// A registry credential for one pull (spec 026 decision 19): held for the pull, never written;
/// its `Debug` leaves the secret out.
#[derive(Clone, PartialEq, Eq)]
pub struct PullAuth {
    /// The registry host.
    pub registry: String,
    /// The user name.
    pub username: String,
    /// The password or token.
    pub secret: String,
}

impl std::fmt::Debug for PullAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PullAuth")
            .field("registry", &self.registry)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// An image the engine holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineImage {
    /// The engine's id.
    pub id: String,
    /// Its references: `registry/repository@digest`, and tags.
    pub references: Vec<String>,
    /// When it was created (seconds since the epoch).
    pub created_s: i64,
    /// Its size on disk, in bytes (0 when the engine does not say).
    pub size_bytes: u64,
}

/// What the engine says about one container beyond its listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inspected {
    /// Restarts by the engine's restart policy.
    pub restarts: u32,
    /// It last ended out of memory.
    pub oom_killed: bool,
    /// Its address on its network.
    pub ip: Option<String>,
    /// The names it is reached by on that network, as the engine lists them (spec 026 / H05
    /// decision 5).
    pub aliases: Vec<String>,
}

/// A TCP connection to `addr` within `timeout`.
pub async fn tcp_check(addr: &str, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// `GET path` on `addr` answered 2xx or 3xx within `timeout`.
pub async fn http_check(addr: &str, host: &str, path: &str, timeout: Duration) -> bool {
    let ask = async {
        let mut stream = tokio::net::TcpStream::connect(addr).await.ok()?;
        let request = format!(
            "GET {path} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: ever-one-node\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut head = [0u8; 16];
        let n = stream.read(&mut head).await.ok()?;
        let text = std::str::from_utf8(&head[..n]).ok()?;
        let status: u16 = text.split_whitespace().nth(1)?.parse().ok()?;
        Some((200..400).contains(&status))
    };
    matches!(tokio::time::timeout(timeout, ask).await, Ok(Some(true)))
}

/// Why the engine refused or failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// The engine does not answer.
    #[error("the container engine does not answer: {0}")]
    Unreachable(String),
    /// The image could not be pulled (missing, or the registry refused).
    #[error("the image could not be pulled: {0}")]
    ImagePull(String),
    /// The engine refused the request.
    #[error("the container engine refused: {0}")]
    Refused(String),
    /// No such object.
    #[error("not found: {0}")]
    NotFound(String),
}

/// Why a replica cannot start, from the engine's refusal (spec 026 decision 16a): the
/// [`ever_one_node_proto::runtime::cannot_start`] cause and, for `Insufficient`, the resource.
/// None for anything that may pass or that the agent cannot name (the engine not answering, a
/// registry that does not answer).
#[must_use]
pub fn cannot_start(e: &EngineError) -> Option<(&'static str, Option<&'static str>)> {
    use ever_one_node_proto::runtime::cannot_start::{
        IMAGE_PULL, INSUFFICIENT, MOUNT, POLICY, PORT_IN_USE,
    };
    let (EngineError::ImagePull(message) | EngineError::Refused(message)) = e else {
        return None;
    };
    let m = message.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| m.contains(n));
    if matches!(e, EngineError::ImagePull(_)) {
        return has(&[
            "not found",
            "manifest unknown",
            "unauthorized",
            "denied",
            "authentication required",
            "no such image",
            "invalid reference format",
        ])
        .then_some((IMAGE_PULL, None));
    }
    let cause = if has(&["port is already allocated", "address already in use"]) {
        (PORT_IN_USE, None)
    } else if has(&["no space left on device"]) {
        (INSUFFICIENT, Some("disk"))
    } else if has(&["minimum memory limit", "cannot allocate memory"]) {
        (INSUFFICIENT, Some("memory"))
    } else if has(&["range of cpus", "cpus available"]) {
        (INSUFFICIENT, Some("cpu"))
    } else if has(&["could not select device driver"]) {
        (INSUFFICIENT, Some("gpu"))
    } else if has(&[
        "invalid mount",
        "bind source path",
        "mount source path",
        "invalid volume specification",
    ]) {
        (MOUNT, None)
    } else if has(&[
        "not allowed",
        "operation not permitted",
        "unknown or invalid runtime",
        "invalid argument",
    ]) {
        (POLICY, None)
    } else {
        return None;
    };
    Some(cause)
}

/// A cause as a person reads it: `Insufficient { resource: memory }`, `PortInUse`.
#[must_use]
pub fn cause_text(cause: &str, resource: Option<&str>) -> String {
    resource.map_or_else(
        || cause.to_owned(),
        |r| format!("{cause} {{ resource: {r} }}"),
    )
}

/// A container to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSpec {
    /// Its name.
    pub name: String,
    /// The image, by digest.
    pub image: String,
    /// The entrypoint and its arguments (empty: the image's).
    pub entrypoint: Vec<String>,
    /// See [`ContainerSpec::entrypoint`].
    pub args: Vec<String>,
    /// Environment values.
    pub env: BTreeMap<String, String>,
    /// Its labels.
    pub labels: BTreeMap<String, String>,
    /// The network it joins, and the name it is reached by there; [`HOST_NETWORK`]: the host's
    /// own network stack (the edge, spec 027 decision 1), with no alias.
    pub network: String,
    /// See [`ContainerSpec::network`].
    pub alias: String,
    /// The networks it joins besides [`ContainerSpec::network`], each by its names there (spec
    /// 089 / H68 decision 12: its app's network, for a process of an app with a helper).
    pub extra_networks: Vec<Join>,
    /// More names it is reached by on [`ContainerSpec::network`] besides its alias (spec 026 /
    /// H05 decision 5: the host its resource's outputs name for it).
    pub aliases: Vec<String>,
    /// The user it runs as.
    pub user: Option<String>,
    /// Its limits.
    pub limits: Limits,
    /// How the engine restarts it (the agent's supervisor adds back-off later, decision 9).
    pub restart: Restart,
    /// What it asks of its container beyond the defaults (decision 11a).
    pub runtime: RuntimeSpec,
    /// Host directories (or named volumes) mounted into it; workloads have none yet (H13 adds
    /// volumes), the edge has its run and data directories.
    pub mounts: Vec<Mount>,
    /// Device throttles: an `image` volume's IO limits on its loop device (spec 034 / H13
    /// decision 11).
    pub throttles: Vec<DeviceThrottle>,
}

impl ContainerSpec {
    /// Every name it is reached by on [`ContainerSpec::network`]: its alias, then its more names.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        std::iter::once(self.alias.clone())
            .chain(self.aliases.iter().cloned())
            .collect()
    }
}

/// One device's IO limits for a container; each absent one is unlimited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceThrottle {
    /// The host device (`/dev/loop3`).
    pub device: String,
    /// Reads, bytes per second.
    pub read_bps: Option<u64>,
    /// Writes, bytes per second.
    pub write_bps: Option<u64>,
    /// Reads per second.
    pub read_iops: Option<u64>,
    /// Writes per second.
    pub write_iops: Option<u64>,
}

/// The engine's network of no network at all: a container on it has only its loopback.
pub const NO_NETWORK: &str = "none";

/// [`ContainerSpec::network`] for the host's own network stack.
pub const HOST_NETWORK: &str = "host";

/// The label of a container with scratch disk (spec 034 / H13): it is removed with its anonymous
/// volumes ([`Engine::remove_with_scratch`]). A container without it keeps them, as before.
pub const LABEL_SCRATCH: &str = "ever.scratch";

/// A host directory, or a named volume, inside a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// An absolute host path, or a volume's name.
    pub source: String,
    /// Where it appears in the container.
    pub target: String,
    /// Mounted read-only.
    pub read_only: bool,
}

/// A named volume as the engine holds it (spec 034 / H13).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineVolume {
    /// Its name.
    pub name: String,
    /// Its labels.
    pub labels: BTreeMap<String, String>,
    /// Where its data is on the host.
    pub mountpoint: Option<String>,
}

/// A one-shot privileged container: the volume helper (spec 034 / H13 decision 8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OneShot {
    /// Its image (the agent's own).
    pub image: String,
    /// The command and its arguments: the whole argv, run in place of the image's entrypoint.
    pub command: Vec<String>,
    /// Host paths bound into it, as `host:container[:options]`.
    pub binds: Vec<String>,
    /// It runs privileged.
    pub privileged: bool,
    /// It shares the host's process namespace (so it can enter the host's mount namespace).
    pub host_pid: bool,
    /// Its labels.
    pub labels: BTreeMap<String, String>,
    /// Device throttles.
    pub throttles: Vec<DeviceThrottle>,
    /// What it reads on its standard input, then end of input: the volume helper's keys.
    pub stdin: Option<SecretInput>,
    /// The user it runs as (`0`); the image's own when absent.
    pub user: Option<String>,
}

/// A one-shot container's standard input: secret (an encrypted volume's keys), so its `Debug`
/// leaves it out, and the engine never logs or stores it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretInput(pub String);

impl std::fmt::Debug for SecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretInput(<redacted>)")
    }
}

/// What a one-shot container left.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OneShotOutput {
    /// Its exit code.
    pub exit_code: i64,
    /// Its standard output.
    pub stdout: String,
    /// Its standard error.
    pub stderr: String,
}

/// How the fake engine answers a one-shot container.
pub type OneShotAnswer = std::sync::Arc<dyn Fn(&OneShot) -> OneShotOutput + Send + Sync>;

/// A container as the engine lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    /// The engine's id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// Its labels.
    pub labels: BTreeMap<String, String>,
    /// `running`, `exited`, `created`, …
    pub state: String,
    /// The exit code once exited.
    pub exit_code: Option<i64>,
    /// Its image.
    pub image: String,
    /// The networks it is on, by name, sorted (spec 089 / H68 decision 12: the agent connects a
    /// running container to its app's network, or disconnects it).
    pub networks: Vec<String>,
}

/// A network a container joins besides its own ([`ContainerSpec::extra_networks`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Join {
    /// The network.
    pub network: String,
    /// The names it is reached by there: its alias, and any more (spec 089 / H68 decision 12:
    /// the host of a database's URL on its app's network).
    pub aliases: Vec<String>,
}

/// A container on a network (spec 088).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Member {
    /// The container's name.
    pub name: String,
    /// It publishes a port of the host.
    pub published: bool,
}

/// A network as the engine lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Network {
    /// The engine's id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// Its labels.
    pub labels: BTreeMap<String, String>,
    /// It has no way out: no gateway, no route beyond its members (spec 088).
    pub internal: bool,
}

/// The engine.
#[async_trait]
pub trait Engine: Send + Sync {
    /// Every container, managed or not, running or not.
    async fn containers(&self) -> Result<Vec<Container>, EngineError>;
    /// Creates a container (not started); answers its id.
    async fn create(&self, spec: &ContainerSpec) -> Result<String, EngineError>;
    /// Starts a container.
    async fn start(&self, id: &str) -> Result<(), EngineError>;
    /// Stops a container: its stop signal, then a kill after `grace_seconds`.
    async fn stop(&self, id: &str, grace_seconds: u32) -> Result<(), EngineError>;
    /// Sends `signal` (`SIGHUP`…) to a running container's main process: a reload after its
    /// certificate files were rewritten (spec H06 decision 10c).
    async fn signal(&self, id: &str, signal: &str) -> Result<(), EngineError>;
    /// Removes a stopped container.
    async fn remove(&self, id: &str) -> Result<(), EngineError>;
    /// Removes a stopped container with its anonymous volumes: the scratch disk One gave it
    /// (spec 034 / H13 decision 13). Only for a container labelled [`LABEL_SCRATCH`].
    async fn remove_with_scratch(&self, id: &str) -> Result<(), EngineError> {
        self.remove(id).await
    }
    /// Every network.
    async fn networks(&self) -> Result<Vec<Network>, EngineError>;
    /// Creates a bridge network, with no way out when `internal` (spec 088: the app
    /// gateway's); answers its id.
    async fn create_network(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
        internal: bool,
    ) -> Result<String, EngineError>;
    /// Removes a network.
    async fn remove_network(&self, id: &str) -> Result<(), EngineError>;
    /// Connects container `id`, created or running, to `network`, reached there by `aliases`,
    /// with no restart (spec 089 / H68 decision 12: a process joins its app's network).
    async fn connect(&self, id: &str, network: &str, aliases: &[String])
    -> Result<(), EngineError>;
    /// Disconnects container `id` from `network`, with no restart.
    async fn disconnect(&self, id: &str, network: &str) -> Result<(), EngineError>;
    /// Makes running container `id` answer on `network` by `aliases`, with no restart (spec 026
    /// / H05 decision 5): it leaves the network and joins it again by them, at the address it
    /// had. Where the engine refuses that address, it joins again at another, so it is never left
    /// off the network; the answer is then its new address (empty when the engine does not say).
    async fn rejoin(
        &self,
        id: &str,
        network: &str,
        aliases: &[String],
    ) -> Result<Option<String>, EngineError>;
    /// The containers on `network` (by name or id), and whether each publishes a port of the host
    /// (spec 088: a way to an app past the gateway).
    async fn members(&self, network: &str) -> Result<Vec<Member>, EngineError>;
    /// Joins `container` to `network`, where it is also known as `aliases` (spec 088: the
    /// gateway as `gateway.ever.internal`). Already joined is no error.
    async fn connect(
        &self,
        network: &str,
        container: &str,
        aliases: &[String],
    ) -> Result<(), EngineError>;
    /// Takes `container` off `network`. Not on it is no error.
    async fn disconnect(&self, network: &str, container: &str) -> Result<(), EngineError>;
    /// Pulls an image unless it is present.
    async fn pull(&self, image: &str) -> Result<(), EngineError>;
    /// Pulls `image` presenting `auth` (a just-in-time credential); without one, as [`pull`].
    ///
    /// [`pull`]: Engine::pull
    async fn pull_with(&self, image: &str, auth: Option<&PullAuth>) -> Result<(), EngineError> {
        let _ = auth;
        self.pull(image).await
    }
    /// Whether the engine holds `image` already (no pull, and no credential, needed).
    async fn has_image(&self, image: &str) -> bool {
        let _ = image;
        false
    }
    /// What the engine says about one container: restarts, out of memory, its address on
    /// `network`.
    async fn inspect(&self, id: &str, network: &str) -> Result<Inspected, EngineError>;
    /// Runs `probe` against a running container (decision 8: from the node). `ip` is its
    /// address on its network, when known.
    async fn probe(&self, container: &Container, ip: Option<&str>, probe: &ProbeSpec) -> bool;
    /// The user an image runs as, when it names one.
    async fn image_user(&self, image: &str) -> Result<Option<String>, EngineError>;
    /// Every image the engine holds.
    async fn images(&self) -> Result<Vec<EngineImage>, EngineError>;
    /// Removes an image (one a container uses is refused by the engine).
    async fn remove_image(&self, id: &str) -> Result<(), EngineError>;
    /// Loads the image tarball at `tar` (a local-mode build's, spec 032 / H11 decision 29), which
    /// holds `reference`; the id the engine gave it.
    async fn load_image(&self, tar: &Path, reference: &str) -> Result<String, EngineError> {
        let _ = (tar, reference);
        Err(EngineError::Refused(
            "this engine does not load image tarballs".into(),
        ))
    }
    /// A container's log lines, oldest first: from `since_s` (seconds since the epoch) on, or
    /// the last `tail`.
    async fn logs(
        &self,
        id: &str,
        since_s: Option<u64>,
        tail: Option<u32>,
    ) -> Result<Vec<EngineLog>, EngineError>;
    /// Every named volume, with its labels (spec 034 / H13).
    async fn volumes(&self) -> Result<Vec<EngineVolume>, EngineError>;
    /// Creates the named volume `name` (the local driver, under the engine's data root) with
    /// `labels`; one of that name that exists is answered as it is.
    async fn create_volume(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<EngineVolume, EngineError>;
    /// Creates the named volume `name` bound to the host directory `device` (the local driver,
    /// `type=none,o=bind`): an `image` volume's mount point (spec 034 / H13 decision 6). One of
    /// that name that exists is answered as it is.
    async fn create_bound_volume(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
        device: &str,
    ) -> Result<EngineVolume, EngineError>;
    /// Removes the named volume `name`; the engine refuses while a container uses it.
    async fn remove_volume(&self, name: &str) -> Result<(), EngineError>;
    /// The running containers that mount the named volume `name`, by name.
    async fn volume_users(&self, name: &str) -> Result<Vec<String>, EngineError>;
    /// Runs `spec` to its end and removes it: what it printed and its exit code.
    async fn run_once(&self, spec: &OneShot) -> Result<OneShotOutput, EngineError>;

    /// Creates `spec`'s container with its standard input open, starts it, and writes `stdin`
    /// to it, then closes it (spec 040: a run's input, never in its arguments or environment).
    /// Answers the container's id, started.
    ///
    /// # Errors
    /// The engine's; an engine that cannot give a container input refuses.
    async fn create_with_stdin(
        &self,
        spec: &ContainerSpec,
        stdin: &[u8],
    ) -> Result<String, EngineError> {
        let _ = (spec, stdin);
        Err(EngineError::Refused(
            "this engine cannot give a container standard input".into(),
        ))
    }
    /// The engine's data root (`/var/lib/docker`): the default storage pool (decision 7).
    async fn data_root(&self) -> Result<Option<String>, EngineError>;

    /// Starts `command` inside the running container `id`, with `env` over the container's own
    /// variables (spec 040 decision 16: a run inside a ready replica). Answers the exec's id.
    ///
    /// # Errors
    /// The engine's; an engine that runs nothing inside a container refuses.
    async fn exec_start(
        &self,
        id: &str,
        command: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<String, EngineError> {
        let _ = (id, command, env);
        Err(EngineError::Refused(
            "this engine runs nothing inside a container".into(),
        ))
    }

    /// Where the exec `exec` stands, with what it printed so far.
    ///
    /// # Errors
    /// [`EngineError::NotFound`] for an exec the engine does not hold (its container is gone).
    async fn exec_state(&self, exec: &str) -> Result<ExecState, EngineError> {
        Err(EngineError::NotFound(format!("exec {exec}")))
    }

    /// Sends `signal` (`TERM` or `KILL`) to the exec's process: a cancel, or a deadline.
    ///
    /// # Errors
    /// The engine's, or the host's.
    async fn exec_signal(&self, exec: &str, signal: &str) -> Result<(), EngineError> {
        let _ = signal;
        Err(EngineError::NotFound(format!("exec {exec}")))
    }
}

/// Where a command started inside a container stands (spec 040 decision 16).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecState {
    /// Whether it still runs.
    pub running: bool,
    /// Its exit code once it ended.
    pub exit_code: Option<i64>,
    /// What it printed so far (stdout and stderr, as they came).
    pub output: String,
}

/// A command the fake engine runs inside a container.
#[derive(Debug, Clone)]
struct FakeExec {
    container: String,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    state: ExecState,
}

#[derive(Debug, Default)]
struct FakeState {
    containers: Vec<(Container, ContainerSpec)>,
    /// Containers joined to networks besides their own, by network and container name, with
    /// their aliases there (spec 088).
    joined: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    /// Containers that publish a port of the host, by name.
    published: std::collections::BTreeSet<String>,
    /// Containers that left the network they were made on, by name.
    left: std::collections::BTreeSet<String>,
    /// Named volumes, by name.
    volumes: BTreeMap<String, EngineVolume>,
    /// Files in named volumes, by volume and path below it (spec 034 / H13 tests).
    volume_files: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    /// Files a container wrote outside its named volumes (its own disk, a tmpfs), by container
    /// name: gone with the container.
    container_files: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    networks: Vec<Network>,
    images: Vec<String>,
    next: u64,
    /// Images whose pull fails.
    unpullable: Vec<String>,
    /// Images a pull needs a credential for: the user name it takes.
    private: BTreeMap<String, String>,
    /// Images whose containers the engine refuses to start, with its message.
    unstartable: BTreeMap<String, String>,
    /// Restarts and out-of-memory per container id.
    health: BTreeMap<String, (u32, bool)>,
    /// Log lines per container id.
    logs: BTreeMap<String, Vec<EngineLog>>,
    /// The fake clock for log lines (nanoseconds).
    clock_ns: u64,
    /// Every call, in order (`create web`, `remove web`, …).
    calls: Vec<String>,
    /// The bytes each container was given on its standard input, by name (never the bytes).
    stdin_bytes: BTreeMap<String, usize>,
    /// The commands run inside containers, by exec id (spec 040 decision 16).
    execs: BTreeMap<String, FakeExec>,
    /// Addresses that moved, by container id: a rejoin the engine took at another address.
    addresses: BTreeMap<String, String>,
    /// A rejoin at the old address is refused (an engine that cannot pin one).
    refuse_pinned: bool,
    /// The names a container was given on a network it joined after its create or rejoined
    /// besides its own, by container id and network.
    joined: BTreeMap<(String, String), Vec<String>>,
}

/// The fake engine's data root.
pub const FAKE_DATA_ROOT: &str = "/var/lib/docker";

/// Where `path` inside `container` lands: `(Some(volume), path below it, read-only)` on a named
/// volume's mount, else `(None, path, false)`.
fn place_in(
    s: &FakeState,
    container: &str,
    path: &str,
) -> Result<(Option<String>, String, bool), String> {
    if !path.starts_with('/') {
        return Err(format!("`{path}` is not an absolute path"));
    }
    let (_, spec) = s
        .containers
        .iter()
        .find(|(c, _)| c.name == container)
        .ok_or_else(|| format!("no container `{container}`"))?;
    let within = |at: &str| {
        let at = at.trim_end_matches('/');
        path == at || path.starts_with(&format!("{at}/"))
    };
    let mount = spec
        .mounts
        .iter()
        .filter(|m| s.volumes.contains_key(&m.source) && within(&m.target))
        .max_by_key(|m| m.target.len());
    Ok(match mount {
        Some(m) => (
            Some(m.source.clone()),
            path[m.target.trim_end_matches('/').len()..]
                .trim_start_matches('/')
                .to_owned(),
            m.read_only,
        ),
        None => (None, path.to_owned(), false),
    })
}

/// An engine in memory: what the reconcile and the conformance suite run against.
#[derive(Default)]
pub struct FakeEngine(Mutex<FakeState>, Mutex<Option<OneShotAnswer>>);

impl std::fmt::Debug for FakeEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FakeEngine")
            .field(&self.0)
            .finish_non_exhaustive()
    }
}

impl FakeEngine {
    /// An empty engine.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers every one-shot container with `answer` from now on (none: exit 127, as an image
    /// without the command would).
    pub fn answer_one_shots(&self, answer: OneShotAnswer) {
        *self.1.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
    }

    /// Adds a container of the person's own (unlabelled, running).
    pub fn add_foreign(&self, name: &str, labels: &[(&str, &str)]) {
        let mut s = self.state();
        s.next += 1;
        let id = format!("c{}", s.next);
        let container = Container {
            id,
            name: name.to_owned(),
            labels: labels
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            state: "running".into(),
            exit_code: None,
            image: "user/own:latest".into(),
            networks: vec!["bridge".into()],
        };
        let spec = ContainerSpec {
            name: name.to_owned(),
            image: container.image.clone(),
            entrypoint: vec![],
            args: vec![],
            env: BTreeMap::new(),
            labels: container.labels.clone(),
            network: "bridge".into(),
            alias: name.to_owned(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: None,
            limits: Limits::default(),
            restart: Restart::Always,
            runtime: RuntimeSpec::default(),
            throttles: Vec::new(),
            mounts: Vec::new(),
        };
        s.containers.push((container, spec));
    }

    /// Makes pulls of `image` fail.
    pub fn refuse_pull(&self, image: &str) {
        self.state().unpullable.push(image.to_owned());
    }

    /// Makes pulls of `image` work again.
    pub fn allow_pull(&self, image: &str) {
        self.state().unpullable.retain(|i| i != image);
    }

    /// Writes a line to a container's log, as the process would.
    pub fn write_log(&self, name: &str, text: &str, stderr: bool) {
        let mut s = self.state();
        let Some(id) = s
            .containers
            .iter()
            .find(|(c, _)| c.name == name)
            .map(|(c, _)| c.id.clone())
        else {
            return;
        };
        s.clock_ns += 1_000;
        let at_ns = 1_700_000_000_000_000_000 + s.clock_ns;
        s.logs.entry(id).or_default().push(EngineLog {
            at_ns,
            stderr,
            text: text.to_owned(),
        });
    }

    /// Has the container named `name` write `text` at `at_ns` (nanoseconds since the epoch),
    /// for a test that needs lines of now rather than the fake's own clock.
    pub fn write_log_at(&self, name: &str, text: &str, stderr: bool, at_ns: u64) {
        let mut s = self.state();
        let Some(id) = s
            .containers
            .iter()
            .find(|(c, _)| c.name == name)
            .map(|(c, _)| c.id.clone())
        else {
            return;
        };
        s.logs.entry(id).or_default().push(EngineLog {
            at_ns,
            stderr,
            text: text.to_owned(),
        });
    }

    /// Makes `image` private: a pull needs `username`'s credential.
    pub fn require_auth(&self, image: &str, username: &str) {
        self.state()
            .private
            .insert(image.to_owned(), username.to_owned());
    }

    /// Refuses to start containers of `image` with the engine's `message` (a port taken, a bad
    /// mount): the container stays created.
    pub fn refuse_start(&self, image: &str, message: &str) {
        self.state()
            .unstartable
            .insert(image.to_owned(), message.to_owned());
    }

    /// Adds an image as if it had been pulled before (an older release's).
    pub fn add_image(&self, image: &str) {
        self.state().images.push(image.to_owned());
    }

    /// The images held, by reference.
    #[must_use]
    pub fn image_refs(&self) -> Vec<String> {
        self.state().images.clone()
    }

    /// Ends a container out of memory (exit 137).
    pub fn oom_kill(&self, name: &str) {
        let mut s = self.state();
        let Some(id) = s
            .containers
            .iter_mut()
            .find(|(c, _)| c.name == name)
            .map(|(c, _)| {
                c.state = "exited".into();
                c.exit_code = Some(137);
                c.id.clone()
            })
        else {
            return;
        };
        s.health.entry(id).or_default().1 = true;
    }

    /// A run's container (spec 040) plays its command when it starts: `echo …` prints its
    /// arguments and ends 0; `sh -c "exit N"` ends N; `oom` is killed for its memory; `sleep …`
    /// runs until it is stopped; anything else ends 0. `None` for any other container.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "the caller answers start's result with it"
    )]
    fn play_run(s: &mut FakeState, id: &str) -> Option<Result<(), EngineError>> {
        let (c, spec) = s.containers.iter_mut().find(|(c, _)| c.id == id)?;
        if !spec
            .labels
            .contains_key(ever_one_node_proto::run::LABEL_RUN)
        {
            return None;
        }
        let argv: Vec<String> = spec.entrypoint.iter().chain(&spec.args).cloned().collect();
        let Some((exit, printed, oom)) = Self::play(&argv) else {
            return Some(Ok(()));
        };
        c.state = "exited".into();
        c.exit_code = Some(exit);
        let id = c.id.clone();
        if oom {
            s.health.entry(id.clone()).or_default().1 = true;
        }
        if let Some(text) = printed {
            s.clock_ns += 1_000;
            let at_ns = 1_700_000_000_000_000_000 + s.clock_ns;
            s.logs.entry(id).or_default().push(EngineLog {
                at_ns,
                stderr: false,
                text,
            });
        }
        Some(Ok(()))
    }

    /// How a command the fake engine runs ends: `echo …` prints its arguments and ends 0;
    /// `sh -c "exit N"` ends N; `oom` is killed for its memory (137); `sleep …` runs until it is
    /// stopped (`None`); anything else ends 0. `(exit code, what it printed, out of memory)`.
    fn play(argv: &[String]) -> Option<(i64, Option<String>, bool)> {
        // A host task's wrappers (spec 040 decision 27): `nsenter … --`, `timeout … <n>s`,
        // `runuser -u <user> --`; what they run is what is played.
        let argv = Self::unwrapped(argv);
        Some(match argv.first().map(String::as_str) {
            Some("sleep") => return None,
            Some("echo") => (0, Some(argv[1..].join(" ")), false),
            Some("oom") => (137, None, true),
            Some("sh") if argv.get(1).map(String::as_str) == Some("-c") => {
                let code = argv
                    .get(2)
                    .and_then(|c| c.trim().strip_prefix("exit "))
                    .and_then(|n| n.trim().parse::<i64>().ok())
                    .unwrap_or(0);
                (code, None, false)
            }
            _ => (0, None, false),
        })
    }

    /// `argv` without a host task's wrappers.
    fn unwrapped(mut argv: &[String]) -> &[String] {
        loop {
            match argv.first().map(String::as_str) {
                Some("nsenter" | "runuser") => {
                    let Some(at) = argv.iter().position(|a| a == "--") else {
                        return argv;
                    };
                    argv = &argv[at + 1..];
                }
                Some("timeout") => {
                    let Some(at) = argv[1..].iter().position(|a| !a.starts_with('-')) else {
                        return argv;
                    };
                    argv = &argv[at + 2..];
                }
                _ => return argv,
            }
        }
    }

    /// The commands run inside containers so far: `(container name, argv, variables)`.
    #[must_use]
    pub fn execs(&self) -> Vec<(String, Vec<String>, BTreeMap<String, String>)> {
        self.state()
            .execs
            .values()
            .map(|e| (e.container.clone(), e.argv.clone(), e.env.clone()))
            .collect()
    }

    /// How many bytes the container `name` was given on its standard input.
    #[must_use]
    pub fn stdin_bytes(&self, name: &str) -> Option<usize> {
        self.state().stdin_bytes.get(name).copied()
    }

    /// The behaviour the conformance image would play, from the container's environment.
    fn behavior(spec: &ContainerSpec) -> &str {
        spec.env.get(BEHAVIOR_ENV).map_or("healthy", String::as_str)
    }

    /// Ends a container with `exit_code` (a crash, an OOM kill).
    pub fn exit(&self, name: &str, exit_code: i64) {
        if let Some((c, _)) = self
            .state()
            .containers
            .iter_mut()
            .find(|(c, _)| c.name == name)
        {
            c.state = "exited".into();
            c.exit_code = Some(exit_code);
        }
    }

    /// Refuses every rejoin at a container's old address from now on, as an engine that cannot
    /// pin one: the container joins again at another.
    pub fn refuse_pinned_addresses(&self) {
        self.state().refuse_pinned = true;
    }

    /// Makes the container `name` one that publishes a port of the host (the engine's own view;
    /// the agent never asks for one).
    pub fn publish(&self, name: &str) {
        self.state().published.insert(name.to_owned());
    }

    /// The containers joined to the network `name` besides their own, with their aliases there.
    #[must_use]
    pub fn joined(&self, name: &str) -> Vec<(String, Vec<String>)> {
        self.state()
            .joined
            .get(name)
            .map(|on| on.iter().map(|(c, a)| (c.clone(), a.clone())).collect())
            .unwrap_or_default()
    }

    /// The spec a container was created with.
    #[must_use]
    pub fn spec(&self, name: &str) -> Option<ContainerSpec> {
        self.state()
            .containers
            .iter()
            .find(|(c, _)| c.name == name)
            .map(|(_, s)| s.clone())
    }

    /// The newest running container of `resource`'s `process` (its labels), by name: after a
    /// replace, the new definition's, even while the old one still drains.
    #[must_use]
    pub fn running(&self, resource: &str, process: &str) -> Option<String> {
        self.state()
            .containers
            .iter()
            .rev()
            .find(|(c, _)| {
                c.state == "running"
                    && c.labels.get("ever.resource").map(String::as_str) == Some(resource)
                    && c.labels.get("ever.process").map(String::as_str) == Some(process)
            })
            .map(|(c, _)| c.name.clone())
    }

    /// Writes `content` at `path` inside `container`, through its mounts: a named volume's
    /// files stay with the volume, anything else with the container.
    ///
    /// # Errors
    /// No such container, a relative path, or a read-only mount.
    pub fn write_in(&self, container: &str, path: &str, content: &[u8]) -> Result<(), String> {
        let mut s = self.state();
        match place_in(&s, container, path)? {
            (Some(_), _, true) => Err(format!("`{path}` is on a read-only mount")),
            (Some(volume), below, false) => {
                s.volume_files
                    .entry(volume)
                    .or_default()
                    .insert(below, content.to_vec());
                Ok(())
            }
            (None, path, _) => {
                s.container_files
                    .entry(container.to_owned())
                    .or_default()
                    .insert(path, content.to_vec());
                Ok(())
            }
        }
    }

    /// The file at `path` inside `container`, through its mounts; `None` when there is none.
    ///
    /// # Errors
    /// No such container, or a relative path.
    pub fn read_in(&self, container: &str, path: &str) -> Result<Option<Vec<u8>>, String> {
        let s = self.state();
        Ok(match place_in(&s, container, path)? {
            (Some(volume), below, _) => s
                .volume_files
                .get(&volume)
                .and_then(|f| f.get(&below))
                .cloned(),
            (None, path, _) => s
                .container_files
                .get(container)
                .and_then(|f| f.get(&path))
                .cloned(),
        })
    }

    /// The calls so far, and forgets them.
    #[must_use]
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.state().calls)
    }
}

#[async_trait]
impl Engine for FakeEngine {
    async fn exec_start(
        &self,
        id: &str,
        command: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<String, EngineError> {
        let mut s = self.state();
        let (c, _) = s
            .containers
            .iter()
            .find(|(c, _)| c.id == id || c.name == id)
            .ok_or_else(|| EngineError::NotFound(id.to_owned()))?;
        if c.state != "running" {
            return Err(EngineError::Refused(format!(
                "container {} is not running",
                c.name
            )));
        }
        let container = c.name.clone();
        s.next += 1;
        let exec = format!("exec-{}", s.next);
        let state = match Self::play(command) {
            None => ExecState {
                running: true,
                ..ExecState::default()
            },
            Some((exit, printed, _)) => ExecState {
                running: false,
                exit_code: Some(exit),
                output: printed.unwrap_or_default(),
            },
        };
        s.calls.push(format!(
            "exec {container} {}",
            command.first().map_or("", String::as_str)
        ));
        s.execs.insert(
            exec.clone(),
            FakeExec {
                container,
                argv: command.to_vec(),
                env: env.clone(),
                state,
            },
        );
        Ok(exec)
    }

    async fn exec_state(&self, exec: &str) -> Result<ExecState, EngineError> {
        let s = self.state();
        let e = s
            .execs
            .get(exec)
            .ok_or_else(|| EngineError::NotFound(format!("exec {exec}")))?;
        // A command inside a container that went ends with it.
        let alive = s
            .containers
            .iter()
            .any(|(c, _)| c.name == e.container && c.state == "running");
        if e.state.running && !alive {
            return Err(EngineError::NotFound(format!("exec {exec}")));
        }
        Ok(e.state.clone())
    }

    async fn exec_signal(&self, exec: &str, signal: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        let e = s
            .execs
            .get_mut(exec)
            .ok_or_else(|| EngineError::NotFound(format!("exec {exec}")))?;
        if e.state.running {
            e.state.running = false;
            e.state.exit_code = Some(if signal == "KILL" { 137 } else { 143 });
        }
        s.calls.push(format!("exec-signal {exec} {signal}"));
        Ok(())
    }

    async fn containers(&self) -> Result<Vec<Container>, EngineError> {
        let mut s = self.state();
        // A crash loop: every look finds it restarting once more, its last exit failing.
        let looping: Vec<String> = s
            .containers
            .iter()
            .filter(|(c, spec)| {
                Self::behavior(spec) == "crash-loop" && matches!(c.state.as_str(), "restarting")
            })
            .map(|(c, _)| c.id.clone())
            .collect();
        for id in looping {
            s.health.entry(id).or_default().0 += 1;
        }
        Ok(s.containers.iter().map(|(c, _)| c.clone()).collect())
    }

    async fn create(&self, spec: &ContainerSpec) -> Result<String, EngineError> {
        let mut s = self.state();
        if !s.images.contains(&spec.image) {
            return Err(EngineError::Refused(format!("no image {}", spec.image)));
        }
        if s.containers.iter().any(|(c, _)| c.name == spec.name) {
            return Err(EngineError::Refused(format!(
                "the name {} is in use",
                spec.name
            )));
        }
        // The host's network always exists, as on a real engine.
        if spec.network != HOST_NETWORK
            && spec.network != NO_NETWORK
            && !s.networks.iter().any(|n| n.name == spec.network)
        {
            return Err(EngineError::Refused(format!("no network {}", spec.network)));
        }
        if let Some(missing) = spec
            .extra_networks
            .iter()
            .find(|j| !s.networks.iter().any(|m| m.name == j.network))
        {
            return Err(EngineError::Refused(format!(
                "no network {}",
                missing.network
            )));
        }
        s.next += 1;
        let id = format!("c{}", s.next);
        s.calls.push(format!("create {}", spec.name));
        s.containers.push((
            Container {
                id: id.clone(),
                name: spec.name.clone(),
                labels: spec.labels.clone(),
                state: "created".into(),
                exit_code: None,
                image: spec.image.clone(),
                networks: {
                    let mut on: Vec<String> = std::iter::once(spec.network.clone())
                        .chain(spec.extra_networks.iter().map(|j| j.network.clone()))
                        .collect();
                    on.sort();
                    on
                },
            },
            spec.clone(),
        ));
        Ok(id)
    }

    async fn create_with_stdin(
        &self,
        spec: &ContainerSpec,
        stdin: &[u8],
    ) -> Result<String, EngineError> {
        let id = self.create(spec).await?;
        self.state()
            .stdin_bytes
            .insert(spec.name.clone(), stdin.len());
        self.start(&id).await?;
        Ok(id)
    }

    async fn start(&self, id: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        let refused = s
            .containers
            .iter()
            .find(|(c, _)| c.id == id)
            .and_then(|(c, _)| s.unstartable.get(&c.image).cloned());
        if let Some(message) = refused {
            return Err(EngineError::Refused(message));
        }
        let crashes = s
            .containers
            .iter()
            .any(|(c, spec)| c.id == id && Self::behavior(spec) == "crash-loop");
        let Some((c, _)) = s.containers.iter_mut().find(|(c, _)| c.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        if crashes {
            c.state = "restarting".into();
            c.exit_code = Some(1);
        } else {
            c.state = "running".into();
            c.exit_code = None;
        }
        let name = c.name.clone();
        s.calls.push(format!("start {name}"));
        if let Some(played) = Self::play_run(&mut s, id) {
            return played;
        }
        // The conformance image writes at least two lines when it starts.
        for (text, stderr) in [("starting", false), ("listening on 8080", false)] {
            s.clock_ns += 1_000;
            let at_ns = 1_700_000_000_000_000_000 + s.clock_ns;
            s.logs.entry(id.to_owned()).or_default().push(EngineLog {
                at_ns,
                stderr,
                text: text.to_owned(),
            });
        }
        Ok(())
    }

    async fn signal(&self, id: &str, signal: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        let Some((c, _)) = s.containers.iter().find(|(c, _)| c.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        let name = c.name.clone();
        s.calls.push(format!("signal {name} {signal}"));
        Ok(())
    }

    async fn stop(&self, id: &str, _grace_seconds: u32) -> Result<(), EngineError> {
        let mut s = self.state();
        let Some((c, _)) = s.containers.iter_mut().find(|(c, _)| c.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        c.state = "exited".into();
        c.exit_code = Some(0);
        let name = c.name.clone();
        s.calls.push(format!("stop {name}"));
        Ok(())
    }

    async fn remove(&self, id: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        let Some(at) = s.containers.iter().position(|(c, _)| c.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        let (c, _) = s.containers.remove(at);
        s.container_files.remove(&c.name);
        // The engine takes a removed container off every network it joined.
        for on in s.joined.values_mut() {
            on.remove(&c.name);
        }
        s.left.remove(&c.name);
        s.calls.push(format!("remove {}", c.name));
        Ok(())
    }

    async fn remove_with_scratch(&self, id: &str) -> Result<(), EngineError> {
        self.remove(id).await?;
        let mut s = self.state();
        if let Some(last) = s.calls.last_mut() {
            *last = last.replacen("remove ", "remove-with-scratch ", 1);
        }
        Ok(())
    }

    async fn networks(&self) -> Result<Vec<Network>, EngineError> {
        Ok(self.state().networks.clone())
    }

    async fn create_network(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
        internal: bool,
    ) -> Result<String, EngineError> {
        let mut s = self.state();
        if s.networks.iter().any(|n| n.name == name) {
            return Err(EngineError::Refused(format!("the network {name} exists")));
        }
        s.next += 1;
        let id = format!("n{}", s.next);
        s.calls.push(format!("network {name}"));
        s.networks.push(Network {
            id: id.clone(),
            name: name.to_owned(),
            labels: labels.clone(),
            internal,
        });
        Ok(id)
    }

    async fn remove_network(&self, id: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        let Some(at) = s.networks.iter().position(|n| n.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        // As the engine: not while a container joined to it is still there.
        let name = s.networks[at].name.clone();
        if s.joined.get(&name).is_some_and(|on| !on.is_empty()) {
            return Err(EngineError::Refused(format!(
                "error while removing network: network {name} has active endpoints"
            )));
        }
        let n = s.networks.remove(at);
        s.joined.remove(&n.name);
        s.calls.push(format!("remove network {}", n.name));
        Ok(())
    }

    async fn connect(
        &self,
        id: &str,
        network: &str,
        aliases: &[String],
    ) -> Result<(), EngineError> {
        let mut s = self.state();
        if !s.networks.iter().any(|n| n.name == network) {
            return Err(EngineError::Refused(format!("no network {network}")));
        }
        let Some((c, _)) = s.containers.iter_mut().find(|(c, _)| c.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        if c.networks.iter().any(|n| n == network) {
            return Err(EngineError::Refused(format!(
                "{} is on {network} already",
                c.name
            )));
        }
        c.networks.push(network.to_owned());
        c.networks.sort();
        let call = format!("connect {} to {network} as {}", c.name, aliases.join(", "));
        s.calls.push(call);
        s.joined
            .insert((id.to_owned(), network.to_owned()), aliases.to_vec());
        Ok(())
    }

    async fn disconnect(&self, id: &str, network: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        let Some((c, _)) = s.containers.iter_mut().find(|(c, _)| c.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        let Some(at) = c.networks.iter().position(|n| n == network) else {
            return Err(EngineError::Refused(format!(
                "{} is not on {network}",
                c.name
            )));
        };
        c.networks.remove(at);
        let call = format!("disconnect {} from {network}", c.name);
        s.calls.push(call);
        s.joined.remove(&(id.to_owned(), network.to_owned()));
        Ok(())
    }

    async fn rejoin(
        &self,
        id: &str,
        network: &str,
        aliases: &[String],
    ) -> Result<Option<String>, EngineError> {
        let mut s = self.state();
        let refuse_pinned = s.refuse_pinned;
        let Some((c, spec)) = s.containers.iter_mut().find(|(c, _)| c.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        // As an engine: only a network the container is on now.
        if !c.networks.iter().any(|n| n == network) || c.state != "running" {
            return Err(EngineError::Refused(format!(
                "{} is not on {network}",
                c.name
            )));
        }
        let call = format!("rejoin {} on {network} as {}", c.name, aliases.join(", "));
        if spec.network == network {
            // The alias stays first, as at create; the rest are the more names.
            spec.aliases = aliases
                .iter()
                .filter(|a| **a != spec.alias)
                .cloned()
                .collect();
        } else {
            s.joined
                .insert((id.to_owned(), network.to_owned()), aliases.to_vec());
        }
        s.calls.push(call);
        if !refuse_pinned {
            return Ok(None);
        }
        let moved = format!("10.0.1.{}", id.trim_start_matches('c'));
        s.addresses.insert(id.to_owned(), moved.clone());
        Ok(Some(moved))
    }

    async fn members(&self, network: &str) -> Result<Vec<Member>, EngineError> {
        let s = self.state();
        let name = s
            .networks
            .iter()
            .find(|n| n.name == network || n.id == network)
            .map(|n| n.name.clone())
            .ok_or_else(|| EngineError::NotFound(network.to_owned()))?;
        let own = s
            .containers
            .iter()
            .filter(|(c, spec)| spec.network == name && !s.left.contains(&c.name))
            .map(|(c, _)| c.name.clone());
        let joined = s
            .joined
            .get(&name)
            .into_iter()
            .flat_map(|on| on.keys().cloned());
        let names: std::collections::BTreeSet<String> = own.chain(joined).collect();
        Ok(names
            .into_iter()
            .map(|name| Member {
                published: s.published.contains(&name),
                name,
            })
            .collect())
    }

    async fn connect(
        &self,
        network: &str,
        container: &str,
        aliases: &[String],
    ) -> Result<(), EngineError> {
        let mut s = self.state();
        let name = s
            .networks
            .iter()
            .find(|n| n.name == network || n.id == network)
            .map(|n| n.name.clone())
            .ok_or_else(|| EngineError::NotFound(network.to_owned()))?;
        let (joining, own) = s
            .containers
            .iter()
            .find(|(c, _)| c.name == container || c.id == container)
            .map(|(c, spec)| (c.name.clone(), spec.network.clone()))
            .ok_or_else(|| EngineError::NotFound(container.to_owned()))?;
        let on_own = !s.left.contains(&joining);
        if own == name && on_own {
            return Ok(());
        }
        // As the engine: a container on none joins no other network.
        if own == NO_NETWORK && on_own {
            return Err(EngineError::Refused(
                "container cannot be connected to multiple networks with one of the networks in \
                 private (none) mode"
                    .to_owned(),
            ));
        }
        s.calls.push(format!("connect {joining} {name}"));
        s.joined
            .entry(name)
            .or_default()
            .entry(joining)
            .or_insert_with(|| aliases.to_vec());
        Ok(())
    }

    async fn disconnect(&self, network: &str, container: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        let Some((leaving, own)) = s
            .containers
            .iter()
            .find(|(c, _)| c.name == container || c.id == container)
            .map(|(c, spec)| (c.name.clone(), spec.network.clone()))
        else {
            return Ok(());
        };
        let resolved = s
            .networks
            .iter()
            .find(|n| n.name == network || n.id == network)
            .map(|n| n.name.clone());
        if own == network || resolved.as_ref() == Some(&own) {
            if s.left.insert(leaving.clone()) {
                s.calls.push(format!("disconnect {leaving} {own}"));
            }
            return Ok(());
        }
        let name = resolved.ok_or_else(|| EngineError::NotFound(network.to_owned()))?;
        let left = s
            .joined
            .get_mut(&name)
            .is_some_and(|on| on.remove(&leaving).is_some());
        if left {
            s.calls.push(format!("disconnect {leaving} {name}"));
        }
        Ok(())
    }

    async fn pull(&self, image: &str) -> Result<(), EngineError> {
        self.pull_with(image, None).await
    }

    async fn pull_with(&self, image: &str, auth: Option<&PullAuth>) -> Result<(), EngineError> {
        let mut s = self.state();
        if let Some(user) = s.private.get(image).cloned()
            && !s.images.iter().any(|i| i == image)
        {
            if auth.is_none_or(|a| a.username != user) {
                return Err(EngineError::ImagePull(format!("{image}: unauthorized")));
            }
            s.calls.push(format!("pull {image} as {user}"));
            s.images.push(image.to_owned());
            return Ok(());
        }
        if s.unpullable.iter().any(|i| i == image) {
            return Err(EngineError::ImagePull(format!("{image}: not found")));
        }
        if !s.images.iter().any(|i| i == image) {
            s.calls.push(format!("pull {image}"));
            s.images.push(image.to_owned());
        }
        Ok(())
    }

    async fn has_image(&self, image: &str) -> bool {
        let image =
            ever_one_node_proto::runtime::local_image_id(image).unwrap_or_else(|| image.to_owned());
        self.state().images.contains(&image)
    }

    async fn load_image(&self, tar: &Path, reference: &str) -> Result<String, EngineError> {
        let bytes = std::fs::read(tar)
            .map_err(|e| EngineError::Refused(format!("{}: {e}", tar.display())))?;
        // The fake's id: a hash of the tarball, in the form an engine's id has.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&bytes, &mut hasher);
        let id = format!(
            "sha256:{}",
            format!("{:016x}", std::hash::Hasher::finish(&hasher)).repeat(4)
        );
        let mut s = self.state();
        s.calls.push(format!("load {reference}"));
        s.images.push(reference.to_owned());
        s.images.push(id.clone());
        Ok(id)
    }

    async fn inspect(&self, id: &str, network: &str) -> Result<Inspected, EngineError> {
        let s = self.state();
        let Some((c, spec)) = s.containers.iter().find(|(c, _)| c.id == id) else {
            return Err(EngineError::NotFound(id.to_owned()));
        };
        let (restarts, oom_killed) = s.health.get(id).copied().unwrap_or_default();
        // As an engine: names and an address only on a network the container is on now.
        let on = c.networks.iter().any(|n| n == network);
        let aliases = if !on {
            Vec::new()
        } else if let Some(names) = s.joined.get(&(id.to_owned(), network.to_owned())) {
            names.clone()
        } else if spec.network == network {
            spec.names()
        } else {
            spec.extra_networks
                .iter()
                .find(|j| j.network == network)
                .map(|j| j.aliases.clone())
                .unwrap_or_default()
        };
        Ok(Inspected {
            restarts,
            oom_killed,
            ip: on.then(|| {
                s.addresses
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| format!("10.0.0.{}", id.trim_start_matches('c')))
            }),
            aliases,
        })
    }

    async fn images(&self) -> Result<Vec<EngineImage>, EngineError> {
        Ok(self
            .state()
            .images
            .iter()
            .enumerate()
            .map(|(n, image)| EngineImage {
                id: format!("img-{image}"),
                references: vec![image.clone()],
                created_s: i64::try_from(n).unwrap_or(0),
                size_bytes: 0,
            })
            .collect())
    }

    async fn remove_image(&self, id: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        let image = id.trim_start_matches("img-").to_owned();
        if s.containers.iter().any(|(c, _)| c.image == image) {
            return Err(EngineError::Refused(format!("image {image} is in use")));
        }
        let before = s.images.len();
        s.images.retain(|i| i != &image);
        if s.images.len() == before {
            return Err(EngineError::NotFound(id.to_owned()));
        }
        s.calls.push(format!("remove image {image}"));
        Ok(())
    }

    async fn logs(
        &self,
        id: &str,
        since_s: Option<u64>,
        tail: Option<u32>,
    ) -> Result<Vec<EngineLog>, EngineError> {
        let s = self.state();
        let lines: Vec<EngineLog> = s
            .logs
            .get(id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|l| since_s.is_none_or(|since| l.at_ns / 1_000_000_000 >= since))
            .collect();
        let skip = tail.map_or(0, |t| lines.len().saturating_sub(t as usize));
        Ok(lines.into_iter().skip(skip).collect())
    }

    async fn image_user(&self, _image: &str) -> Result<Option<String>, EngineError> {
        Ok(None)
    }

    async fn volumes(&self) -> Result<Vec<EngineVolume>, EngineError> {
        Ok(self.state().volumes.values().cloned().collect())
    }

    async fn create_volume(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<EngineVolume, EngineError> {
        let mut s = self.state();
        if let Some(there) = s.volumes.get(name) {
            return Ok(there.clone());
        }
        let volume = EngineVolume {
            name: name.to_owned(),
            labels: labels.clone(),
            mountpoint: Some(format!("{FAKE_DATA_ROOT}/volumes/{name}/_data")),
        };
        s.volumes.insert(name.to_owned(), volume.clone());
        s.calls.push(format!("create_volume {name}"));
        Ok(volume)
    }

    async fn create_bound_volume(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
        device: &str,
    ) -> Result<EngineVolume, EngineError> {
        let mut s = self.state();
        if let Some(there) = s.volumes.get(name) {
            return Ok(there.clone());
        }
        let volume = EngineVolume {
            name: name.to_owned(),
            labels: labels.clone(),
            mountpoint: Some(device.to_owned()),
        };
        s.volumes.insert(name.to_owned(), volume.clone());
        s.calls.push(format!("create_bound_volume {name} {device}"));
        Ok(volume)
    }

    async fn run_once(&self, spec: &OneShot) -> Result<OneShotOutput, EngineError> {
        self.state().calls.push(format!(
            "run_once {} {}",
            spec.image,
            spec.command.join(" ")
        ));
        let answer = self
            .1
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(answer.map_or_else(
            || OneShotOutput {
                exit_code: 127,
                stderr: format!("{}: not found", spec.command.join(" ")),
                ..OneShotOutput::default()
            },
            |answer| answer(spec),
        ))
    }

    async fn volume_users(&self, name: &str) -> Result<Vec<String>, EngineError> {
        Ok(self
            .state()
            .containers
            .iter()
            .filter(|(c, spec)| {
                c.state == "running" && spec.mounts.iter().any(|m| m.source == name)
            })
            .map(|(c, _)| c.name.clone())
            .collect())
    }

    async fn remove_volume(&self, name: &str) -> Result<(), EngineError> {
        let mut s = self.state();
        if !s.volumes.contains_key(name) {
            return Err(EngineError::NotFound(name.to_owned()));
        }
        if let Some((c, _)) = s
            .containers
            .iter()
            .find(|(_, spec)| spec.mounts.iter().any(|m| m.source == name))
        {
            return Err(EngineError::Refused(format!(
                "remove {name}: volume is in use by {}",
                c.name
            )));
        }
        s.volumes.remove(name);
        s.volume_files.remove(name);
        s.calls.push(format!("remove_volume {name}"));
        Ok(())
    }

    async fn data_root(&self) -> Result<Option<String>, EngineError> {
        Ok(Some(FAKE_DATA_ROOT.to_owned()))
    }

    async fn probe(&self, container: &Container, _ip: Option<&str>, _probe: &ProbeSpec) -> bool {
        let s = self.state();
        s.containers
            .iter()
            .find(|(c, _)| c.id == container.id)
            .is_some_and(|(c, spec)| c.state == "running" && Self::behavior(spec) == "healthy")
    }
}

#[cfg(test)]
mod cannot_start_tests {
    use super::{EngineError, cannot_start, cause_text};

    /// Spec 026 decision 16a: each refusal the agent can name before any probe is typed; what
    /// may pass is not.
    #[test]
    fn engine_refusals_are_typed() {
        let refused = |m: &str| cannot_start(&EngineError::Refused(m.to_owned()));
        assert_eq!(
            refused(
                "driver failed programming external connectivity: Bind for 0.0.0.0:80 failed: port is already allocated"
            ),
            Some(("PortInUse", None))
        );
        assert_eq!(
            refused("rootlessport listen tcp 0.0.0.0:80: bind: address already in use"),
            Some(("PortInUse", None))
        );
        assert_eq!(
            refused("write /var/lib/docker/tmp: no space left on device"),
            Some(("Insufficient", Some("disk")))
        );
        assert_eq!(
            refused("Minimum memory limit allowed is 6MB"),
            Some(("Insufficient", Some("memory")))
        );
        assert_eq!(
            refused("Range of CPUs is from 0.01 to 2.00, as there are only 2 CPUs available"),
            Some(("Insufficient", Some("cpu")))
        );
        assert_eq!(
            refused(r#"could not select device driver "" with capabilities: [[gpu]]"#),
            Some(("Insufficient", Some("gpu")))
        );
        assert_eq!(
            refused(r#"invalid mount config for type "bind": bind source path does not exist: /x"#),
            Some(("Mount", None))
        );
        assert_eq!(
            refused("unknown or invalid runtime name: nvidia"),
            Some(("Policy", None))
        );
        assert_eq!(refused("the name is in use"), None);
        let pull = |m: &str| cannot_start(&EngineError::ImagePull(m.to_owned()));
        assert_eq!(
            pull("ghcr.io/acme/web@sha256:1: manifest unknown"),
            Some(("ImagePull", None))
        );
        assert_eq!(
            pull("ghcr.io/acme/web: unauthorized"),
            Some(("ImagePull", None))
        );
        assert_eq!(pull("dial tcp: i/o timeout"), None, "may pass");
        assert_eq!(
            cannot_start(&EngineError::Unreachable("no socket".into())),
            None
        );
        assert_eq!(
            cause_text("Insufficient", Some("memory")),
            "Insufficient { resource: memory }"
        );
        assert_eq!(cause_text("PortInUse", None), "PortInUse");
    }
}
