//! The Docker Engine provider (spec 026 / H05 decision 1): the engine's API on its socket, through
//! `bollard`. Podman serves the same API on its compatible socket, so this provider runs it too;
//! where the two differ the difference lives here.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use async_trait::async_trait;
use bollard::Docker;
use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, DeviceMapping, DeviceRequest, EndpointSettings,
    HostConfig, NetworkConnectRequest, NetworkCreateRequest, NetworkDisconnectRequest,
    NetworkingConfig, PortMap, ResourcesUlimits, RestartPolicy, RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, KillContainerOptionsBuilder,
    ListContainersOptionsBuilder, ListNetworksOptionsBuilder, RemoveContainerOptionsBuilder,
    StopContainerOptionsBuilder,
};
use ever_one_node_proto::runtime::{Gpu, ProbeKind, ProbeSpec, Restart};
use futures_util::StreamExt as _;

use super::{
    Container, ContainerSpec, Engine, EngineError, EngineImage, EngineLog, Inspected, Member,
    Network, PullAuth,
};

/// The engine's own name for `image`: a local-mode image (`ever.local/…@sha256:<id>`, spec 032 /
/// H11 decision 29) is the engine's id, any other reference itself.
fn engine_ref(image: &str) -> String {
    ever_one_node_proto::runtime::local_image_id(image).unwrap_or_else(|| image.to_owned())
}

/// The engine on a socket.
pub struct DockerEngine {
    docker: Docker,
    /// The agent's own image (`ONE_AGENT_IMAGE`) in the container packaging: what signals a
    /// command run inside a container when the agent cannot reach the host's processes itself.
    helper_image: Option<String>,
    /// What each command run inside a container printed, read off its attach as it comes
    /// (spec 040 decision 16), until its end is reported.
    execs: std::sync::Arc<std::sync::Mutex<HashMap<String, ExecOutput>>>,
}

/// An exec's output and the task reading it.
struct ExecOutput {
    text: std::sync::Arc<std::sync::Mutex<String>>,
    reader: Option<tokio::task::JoinHandle<()>>,
}

/// The most an exec's output buffer holds before its oldest half goes: a run keeps only its
/// tail (`TAIL_BYTES`).
const EXEC_BUFFER_BYTES: usize = 64 * 1024;

/// `text` with its oldest part dropped when longer than [`EXEC_BUFFER_BYTES`], at a character
/// boundary.
fn keep_tail(text: &mut String) {
    if text.len() <= EXEC_BUFFER_BYTES {
        return;
    }
    let mut cut = text.len() - EXEC_BUFFER_BYTES / 2;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    text.drain(..cut);
}

/// The signal's name as `kill -s` takes it: `KILL`, else `TERM`.
fn signal_name(signal: &str) -> &'static str {
    if signal == "KILL" { "KILL" } else { "TERM" }
}

/// The one-shot container that sends `signal` to the host process `pid` (spec 040): the agent's own
/// image, as root, in the host's process namespace, with no network or mounts. The container
/// packaging's agent shares neither the host's processes nor its `kill`.
fn signal_shot(image: &str, pid: i64, signal: &str) -> super::OneShot {
    super::OneShot {
        image: image.to_owned(),
        command: vec![
            "sh".into(),
            "-c".into(),
            format!("kill -s {} {pid}", signal_name(signal)),
        ],
        host_pid: true,
        user: Some("0".into()),
        labels: std::collections::BTreeMap::from([(
            crate::volumes::image::HELPER_LABEL.to_owned(),
            "exec-signal".to_owned(),
        )]),
        ..super::OneShot::default()
    }
}

/// Sends `signal` (`TERM`, `KILL`) to the host process `pid` with the host's `kill`: the
/// engine's API stops no command run inside a container.
async fn kill_host(pid: i64, signal: &str) -> Result<(), EngineError> {
    let signal = signal_name(signal);
    let status = tokio::process::Command::new("kill")
        .arg("-s")
        .arg(signal)
        .arg(pid.to_string())
        .status()
        .await
        .map_err(|e| EngineError::Refused(format!("kill: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(EngineError::Refused(format!(
            "kill -s {signal} {pid}: {status}"
        )))
    }
}

/// The engine's options of a tmpfs: its size, and its owner and mode when set (spec 034 / H13; the
/// mode in octal, as `mount` reads it). `throttles` as the engine's block IO limits: read and write
/// bytes per second, then reads and writes per second; `None` for a kind no throttle limits.
type Blkio = Option<Vec<bollard::models::ThrottleDevice>>;

/// A one-shot container's command as the engine's entrypoint and arguments: the command is the
/// whole argv, whatever entrypoint its image declares (the node image's is `ever-node`, which
/// would otherwise run `ever-node ever-node volume-helper …`).
fn one_shot_argv(command: &[String]) -> (Option<Vec<String>>, Option<Vec<String>>) {
    match command.split_first() {
        Some((program, args)) => (Some(vec![program.clone()]), Some(args.to_vec())),
        None => (None, None),
    }
}

fn blkio(throttles: &[super::DeviceThrottle]) -> (Blkio, Blkio, Blkio, Blkio) {
    let of = |rate: fn(&super::DeviceThrottle) -> Option<u64>| {
        let devices: Vec<bollard::models::ThrottleDevice> = throttles
            .iter()
            .filter_map(|t| {
                Some(bollard::models::ThrottleDevice {
                    path: Some(t.device.clone()),
                    rate: Some(i64::try_from(rate(t)?).unwrap_or(i64::MAX)),
                })
            })
            .collect();
        (!devices.is_empty()).then_some(devices)
    };
    (
        of(|t| t.read_bps),
        of(|t| t.write_bps),
        of(|t| t.read_iops),
        of(|t| t.write_iops),
    )
}

fn tmpfs_options(t: &ever_one_node_proto::runtime::Tmpfs) -> String {
    [
        Some(format!("size={}m", t.size_mib)),
        t.uid.map(|uid| format!("uid={uid}")),
        t.gid.map(|gid| format!("gid={gid}")),
        t.mode.map(|mode| format!("mode={mode:o}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(",")
}

/// An engine volume as the agent keeps it.
fn volume_of(v: bollard::models::Volume) -> super::EngineVolume {
    super::EngineVolume {
        name: v.name,
        labels: v.labels.into_iter().collect(),
        mountpoint: Some(v.mountpoint).filter(|m| !m.is_empty()),
    }
}

/// A port map that binds a port of the host: any binding, since one without a host port takes a
/// port the engine picks (a port only exposed has no binding).
fn binds(ports: &PortMap) -> bool {
    ports
        .values()
        .flatten()
        .any(|bindings| !bindings.is_empty())
}

fn error(e: bollard::errors::Error) -> EngineError {
    match e {
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message,
        } => EngineError::NotFound(message),
        bollard::errors::Error::DockerResponseServerError { message, .. } => {
            EngineError::Refused(message)
        }
        other => EngineError::Unreachable(other.to_string()),
    }
}

/// The exit code in a summary's status text (`Exited (137) 3 minutes ago`, `Restarting (1) 2
/// seconds ago`).
fn exit_code(status: &str) -> Option<i64> {
    let rest = status
        .strip_prefix("Exited (")
        .or_else(|| status.strip_prefix("Restarting ("))?;
    rest.split(')').next()?.parse().ok()
}

fn state(s: Option<ContainerSummaryStateEnum>) -> String {
    match s {
        Some(ContainerSummaryStateEnum::CREATED) => "created",
        Some(ContainerSummaryStateEnum::RUNNING) => "running",
        Some(ContainerSummaryStateEnum::PAUSED) => "paused",
        Some(ContainerSummaryStateEnum::RESTARTING) => "restarting",
        Some(ContainerSummaryStateEnum::REMOVING) => "removing",
        Some(ContainerSummaryStateEnum::EXITED) => "exited",
        Some(ContainerSummaryStateEnum::DEAD) => "dead",
        _ => "unknown",
    }
    .to_owned()
}

fn hash_map(map: &BTreeMap<String, String>) -> HashMap<String, String> {
    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// `/dev/x[:/dev/y[:rwm]]` as the engine's device mapping.
fn device(text: &str) -> DeviceMapping {
    let mut parts = text.split(':');
    let host = parts.next().unwrap_or_default().to_owned();
    let inside = parts.next().map_or_else(|| host.clone(), str::to_owned);
    let perms = parts.next().unwrap_or("rwm").to_owned();
    DeviceMapping {
        path_on_host: Some(host),
        path_in_container: Some(inside),
        cgroup_permissions: Some(perms),
    }
}

impl DockerEngine {
    /// Runs `command` in the container; whether it exited 0.
    async fn exec_ok(&self, id: &str, command: &[String]) -> bool {
        let config = bollard::models::ExecConfig {
            cmd: Some(command.to_vec()),
            attach_stdout: Some(false),
            attach_stderr: Some(false),
            ..bollard::models::ExecConfig::default()
        };
        let Ok(created) = self.docker.create_exec(id, config).await else {
            return false;
        };
        let started = self
            .docker
            .start_exec(
                &created.id,
                Some(bollard::exec::StartExecOptions {
                    detach: true,
                    tty: false,
                    output_capacity: None,
                }),
            )
            .await;
        if started.is_err() {
            return false;
        }
        loop {
            match self.docker.inspect_exec(&created.id).await {
                Ok(e) if e.running == Some(true) => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                Ok(e) => return e.exit_code == Some(0),
                Err(_) => return false,
            }
        }
    }

    /// The engine at `socket` (`/var/run/docker.sock`, or Podman's `/run/podman/podman.sock`).
    ///
    /// # Errors
    /// When the client cannot be made (the socket is checked at the first call).
    pub fn connect(socket: &Path) -> Result<Self, EngineError> {
        let docker = Docker::connect_with_socket(
            &socket.to_string_lossy(),
            120,
            bollard::API_DEFAULT_VERSION,
        )
        .map_err(error)?;
        Ok(Self {
            docker,
            execs: std::sync::Arc::default(),
            helper_image: None,
        })
    }

    /// The same engine, signalling a command run inside a container through a one-shot container of
    /// `image` (the agent's own, `ONE_AGENT_IMAGE`) when the host's `kill` does not reach it: the
    /// container packaging (spec 040).
    #[must_use]
    pub fn with_helper_image(mut self, image: Option<String>) -> Self {
        self.helper_image = image;
        self
    }

    /// What `spec` asks the engine for: decision 10's limits (memory reserved at half the
    /// limit, 4096 processes unless set, GPUs by device request), decision 11's defaults (every
    /// capability dropped and only the asked ones added back, `no-new-privileges`, the engine's
    /// default seccomp profile, no host namespaces) and decision 11a's typed options.
    #[must_use]
    pub fn body(spec: &ContainerSpec) -> ContainerCreateBody {
        let restart = match spec.restart {
            Restart::Always => RestartPolicyNameEnum::UNLESS_STOPPED,
            Restart::OnFailure => RestartPolicyNameEnum::ON_FAILURE,
            Restart::Never => RestartPolicyNameEnum::NO,
        };
        let rt = &spec.runtime;
        let memory =
            (spec.limits.memory_mib > 0).then(|| i64::from(spec.limits.memory_mib) * 1024 * 1024);
        let (read_bps, write_bps, read_iops, write_iops) = blkio(&spec.throttles);
        let host = HostConfig {
            memory,
            memory_reservation: memory.map(|m| m / 2),
            cap_drop: Some(vec!["ALL".into()]),
            cap_add: (!rt.cap_add.is_empty()).then(|| rt.cap_add.clone()),
            sysctls: (!rt.sysctls.is_empty()).then(|| hash_map(&rt.sysctls)),
            devices: (!rt.devices.is_empty())
                .then(|| rt.devices.iter().map(|d| device(d)).collect()),
            device_requests: spec.limits.gpu.map(|gpu| {
                vec![DeviceRequest {
                    count: Some(match gpu {
                        Gpu::All => -1,
                        Gpu::Count(n) => i64::from(n),
                    }),
                    capabilities: Some(vec![vec!["gpu".into()]]),
                    ..DeviceRequest::default()
                }]
            }),
            shm_size: rt.shm_mib.map(|m| i64::from(m) * 1024 * 1024),
            tmpfs: (!rt.tmpfs.is_empty()).then(|| {
                rt.tmpfs
                    .iter()
                    .map(|t| (t.path.clone(), tmpfs_options(t)))
                    .collect()
            }),
            init: rt.init,
            extra_hosts: (!rt.extra_hosts.is_empty()).then(|| rt.extra_hosts.clone()),
            ulimits: (!rt.ulimits.is_empty()).then(|| {
                rt.ulimits
                    .iter()
                    .map(|(name, l)| ResourcesUlimits {
                        name: Some(name.clone()),
                        soft: Some(l.soft),
                        hard: Some(l.hard),
                    })
                    .collect()
            }),
            readonly_rootfs: rt.read_only_root,
            privileged: Some(rt.privileged),
            nano_cpus: (spec.limits.cpu_millis > 0)
                .then(|| i64::from(spec.limits.cpu_millis) * 1_000_000),
            pids_limit: Some(i64::from(spec.limits.pids.unwrap_or(4096))),
            restart_policy: Some(RestartPolicy {
                name: Some(restart),
                maximum_retry_count: None,
            }),
            security_opt: Some(vec!["no-new-privileges:true".into()]),
            network_mode: Some(spec.network.clone()),
            binds: (!spec.mounts.is_empty()).then(|| {
                spec.mounts
                    .iter()
                    .map(|m| {
                        let mode = if m.read_only { ":ro" } else { "" };
                        format!("{}:{}{mode}", m.source, m.target)
                    })
                    .collect()
            }),
            blkio_device_read_bps: read_bps,
            blkio_device_write_bps: write_bps,
            blkio_device_read_iops: read_iops,
            blkio_device_write_iops: write_iops,
            ..HostConfig::default()
        };
        let mut endpoints = HashMap::new();
        // The host's network and no network have no aliases (the engine refuses them there: they
        // are for user-defined networks only).
        if spec.network != super::HOST_NETWORK && spec.network != super::NO_NETWORK {
            endpoints.insert(
                spec.network.clone(),
                EndpointSettings {
                    aliases: Some(spec.names()),
                    ..EndpointSettings::default()
                },
            );
        }
        ContainerCreateBody {
            image: Some(engine_ref(&spec.image)),
            entrypoint: (!spec.entrypoint.is_empty()).then(|| spec.entrypoint.clone()),
            cmd: (!spec.args.is_empty()).then(|| spec.args.clone()),
            env: Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            labels: Some(hash_map(&spec.labels)),
            user: spec.user.clone(),
            hostname: rt.hostname.clone(),
            stop_signal: rt.stop_signal.clone(),
            host_config: Some(host),
            networking_config: Some(NetworkingConfig {
                endpoints_config: Some(endpoints),
            }),
            // Scratch disk (spec 034 / H13): anonymous volumes, removed with the container.
            volumes: (!rt.scratch.is_empty())
                .then(|| rt.scratch.iter().map(|s| s.path.clone()).collect()),
            ..ContainerCreateBody::default()
        }
    }
}

impl DockerEngine {
    /// Joins the created container `id` to `spec`'s extra networks by its names there, before it
    /// starts (spec 089 / H68 decision 12: its app's network). One network per create works on
    /// every engine version; a container that cannot join goes, so the next apply creates it
    /// again.
    async fn join_networks(&self, id: &str, spec: &ContainerSpec) -> Result<(), EngineError> {
        for join in &spec.extra_networks {
            if let Err(e) = Engine::connect(self, id, &join.network, &join.aliases).await {
                let _ = self
                    .docker
                    .remove_container(id, Some(RemoveContainerOptionsBuilder::new().build()))
                    .await;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Starts the created container `id`, hands it `stdin` (then the end of its input), waits for
    /// its end, and reads what it printed. The input goes over an attach, which the engine never
    /// logs.
    async fn run_to_end(
        &self,
        id: &str,
        stdin: Option<&super::SecretInput>,
    ) -> Result<super::OneShotOutput, EngineError> {
        use tokio::io::AsyncWriteExt as _;
        let input = match stdin {
            Some(_) => Some(
                self.docker
                    .attach_container(
                        id,
                        Some(
                            bollard::query_parameters::AttachContainerOptionsBuilder::default()
                                .stdin(true)
                                .stream(true)
                                .build(),
                        ),
                    )
                    .await
                    .map_err(error)?
                    .input,
            ),
            None => None,
        };
        self.docker
            .start_container(id, None::<bollard::query_parameters::StartContainerOptions>)
            .await
            .map_err(error)?;
        if let (Some(mut input), Some(super::SecretInput(text))) = (input, stdin) {
            let wrote = async {
                input.write_all(text.as_bytes()).await?;
                input.write_all(b"\n").await?;
                input.flush().await?;
                // The end of its input (the container reads one line, so it need not wait for it).
                input.shutdown().await
            }
            .await;
            wrote.map_err(|e| {
                EngineError::Unreachable(format!("the container's input was not written: {e}"))
            })?;
        }
        let mut waits = self
            .docker
            .wait_container(id, None::<bollard::query_parameters::WaitContainerOptions>);
        let mut exit_code = -1;
        while let Some(waited) = waits.next().await {
            match waited {
                Ok(w) => exit_code = w.status_code,
                // A non-zero exit arrives as this error, with its code.
                Err(bollard::errors::Error::DockerContainerWaitError { code, .. }) => {
                    exit_code = code;
                }
                Err(e) => return Err(error(e)),
            }
        }
        let options = bollard::query_parameters::LogsOptions {
            stdout: true,
            stderr: true,
            ..bollard::query_parameters::LogsOptions::default()
        };
        let mut logs = self.docker.logs(id, Some(options));
        let mut out = super::OneShotOutput {
            exit_code,
            ..super::OneShotOutput::default()
        };
        while let Some(frame) = logs.next().await {
            match frame.map_err(error)? {
                bollard::container::LogOutput::StdErr { message } => {
                    out.stderr.push_str(&String::from_utf8_lossy(&message));
                }
                bollard::container::LogOutput::StdOut { message }
                | bollard::container::LogOutput::Console { message } => {
                    out.stdout.push_str(&String::from_utf8_lossy(&message));
                }
                bollard::container::LogOutput::StdIn { .. } => {}
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl Engine for DockerEngine {
    async fn exec_start(
        &self,
        id: &str,
        command: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<String, EngineError> {
        let config = bollard::models::ExecConfig {
            cmd: Some(command.to_vec()),
            env: Some(env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..bollard::models::ExecConfig::default()
        };
        let created = self.docker.create_exec(id, config).await.map_err(error)?;
        let started = self
            .docker
            .start_exec(
                &created.id,
                Some(bollard::exec::StartExecOptions {
                    detach: false,
                    tty: false,
                    output_capacity: None,
                }),
            )
            .await
            .map_err(error)?;
        let text = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let reader = match started {
            bollard::exec::StartExecResults::Attached { mut output, .. } => {
                let text = text.clone();
                Some(tokio::spawn(async move {
                    while let Some(Ok(chunk)) = output.next().await {
                        let mut kept = text
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        kept.push_str(&String::from_utf8_lossy(&chunk.into_bytes()));
                        keep_tail(&mut kept);
                    }
                }))
            }
            bollard::exec::StartExecResults::Detached => None,
        };
        self.execs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(created.id.clone(), ExecOutput { text, reader });
        Ok(created.id)
    }

    async fn exec_state(&self, exec: &str) -> Result<super::ExecState, EngineError> {
        let inspected = self.docker.inspect_exec(exec).await.map_err(error)?;
        let running = inspected.running == Some(true);
        let ended = if running {
            None
        } else {
            self.execs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(exec)
        };
        let output = match ended {
            // Its end is reported once: what the reader has yet to take in comes first.
            Some(out) => {
                if let Some(reader) = out.reader {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), reader).await;
                }
                out.text
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            }
            None => self
                .execs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(exec)
                .map(|o| {
                    o.text
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                })
                .unwrap_or_default(),
        };
        Ok(super::ExecState {
            running,
            exit_code: inspected.exit_code,
            output,
        })
    }

    async fn exec_signal(&self, exec: &str, signal: &str) -> Result<(), EngineError> {
        let inspected = self.docker.inspect_exec(exec).await.map_err(error)?;
        let Some(pid) = inspected
            .pid
            .filter(|p| *p > 0 && inspected.running == Some(true))
        else {
            return Ok(());
        };
        match (kill_host(pid, signal).await, &self.helper_image) {
            (Ok(()), _) => Ok(()),
            // The container packaging: the agent sees neither the host's processes nor a `kill`.
            (Err(_), Some(image)) => {
                let out = self.run_once(&signal_shot(image, pid, signal)).await?;
                if out.exit_code == 0 {
                    Ok(())
                } else {
                    Err(EngineError::Refused(format!(
                        "kill -s {} {pid} (exit {}): {}",
                        signal_name(signal),
                        out.exit_code,
                        out.stderr.trim()
                    )))
                }
            }
            (Err(e), None) => Err(e),
        }
    }

    async fn containers(&self) -> Result<Vec<Container>, EngineError> {
        let list = self
            .docker
            .list_containers(Some(ListContainersOptionsBuilder::new().all(true).build()))
            .await
            .map_err(error)?;
        Ok(list
            .into_iter()
            .map(|c| Container {
                id: c.id.unwrap_or_default(),
                name: c
                    .names
                    .and_then(|n| n.into_iter().next())
                    .unwrap_or_default()
                    .trim_start_matches('/')
                    .to_owned(),
                labels: c.labels.unwrap_or_default().into_iter().collect(),
                exit_code: c.status.as_deref().and_then(exit_code),
                state: state(c.state),
                image: c.image.unwrap_or_default(),
                networks: {
                    let mut on: Vec<String> = c
                        .network_settings
                        .and_then(|n| n.networks)
                        .map(|n| n.into_keys().collect())
                        .unwrap_or_default();
                    on.sort();
                    on
                },
            })
            .collect())
    }

    async fn create(&self, spec: &ContainerSpec) -> Result<String, EngineError> {
        let created = self
            .docker
            .create_container(
                Some(
                    CreateContainerOptionsBuilder::new()
                        .name(&spec.name)
                        .build(),
                ),
                Self::body(spec),
            )
            .await
            .map_err(error)?;
        self.join_networks(&created.id, spec).await?;
        Ok(created.id)
    }

    async fn start(&self, id: &str) -> Result<(), EngineError> {
        self.docker
            .start_container(id, None::<bollard::query_parameters::StartContainerOptions>)
            .await
            .map_err(error)
    }

    async fn create_with_stdin(
        &self,
        spec: &ContainerSpec,
        stdin: &[u8],
    ) -> Result<String, EngineError> {
        use tokio::io::AsyncWriteExt as _;
        let mut body = Self::body(spec);
        body.open_stdin = Some(true);
        body.stdin_once = Some(true);
        body.attach_stdin = Some(true);
        let created = self
            .docker
            .create_container(
                Some(
                    CreateContainerOptionsBuilder::new()
                        .name(&spec.name)
                        .build(),
                ),
                body,
            )
            .await
            .map_err(error)?;
        self.join_networks(&created.id, spec).await?;
        // Attached before it starts, so nothing it reads is lost.
        let attached = self
            .docker
            .attach_container(
                &created.id,
                Some(
                    bollard::query_parameters::AttachContainerOptionsBuilder::new()
                        .stream(true)
                        .stdin(true)
                        .build(),
                ),
            )
            .await
            .map_err(error)?;
        self.start(&created.id).await?;
        let mut input = attached.input;
        let written = async {
            input.write_all(stdin).await?;
            input.shutdown().await
        }
        .await;
        written.map_err(|e| EngineError::Refused(format!("writing the standard input: {e}")))?;
        Ok(created.id)
    }

    async fn signal(&self, id: &str, signal: &str) -> Result<(), EngineError> {
        self.docker
            .kill_container(
                id,
                Some(KillContainerOptionsBuilder::new().signal(signal).build()),
            )
            .await
            .map_err(error)
    }

    async fn stop(&self, id: &str, grace_seconds: u32) -> Result<(), EngineError> {
        let grace = i32::try_from(grace_seconds).unwrap_or(i32::MAX);
        match self
            .docker
            .stop_container(
                id,
                Some(StopContainerOptionsBuilder::new().t(grace).build()),
            )
            .await
        {
            // Already stopped.
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            other => other.map_err(error),
        }
    }

    async fn remove(&self, id: &str) -> Result<(), EngineError> {
        self.docker
            .remove_container(id, Some(RemoveContainerOptionsBuilder::new().build()))
            .await
            .map_err(error)
    }

    async fn remove_with_scratch(&self, id: &str) -> Result<(), EngineError> {
        self.docker
            .remove_container(
                id,
                Some(RemoveContainerOptionsBuilder::new().v(true).build()),
            )
            .await
            .map_err(error)
    }

    async fn networks(&self) -> Result<Vec<Network>, EngineError> {
        let list = self
            .docker
            .list_networks(Some(ListNetworksOptionsBuilder::new().build()))
            .await
            .map_err(error)?;
        Ok(list
            .into_iter()
            .map(|n| Network {
                id: n.id.unwrap_or_default(),
                name: n.name.unwrap_or_default(),
                labels: n.labels.unwrap_or_default().into_iter().collect(),
                internal: n.internal == Some(true),
            })
            .collect())
    }

    async fn create_network(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
        internal: bool,
    ) -> Result<String, EngineError> {
        // A bridge per project-environment: the engine keeps bridges apart (decision 5). An
        // internal one has no gateway: its members reach only each other.
        let created = self
            .docker
            .create_network(NetworkCreateRequest {
                name: name.to_owned(),
                driver: Some("bridge".into()),
                internal: Some(internal),
                labels: Some(hash_map(labels)),
                ..NetworkCreateRequest::default()
            })
            .await
            .map_err(error)?;
        Ok(created.id)
    }

    async fn remove_network(&self, id: &str) -> Result<(), EngineError> {
        self.docker.remove_network(id).await.map_err(error)
    }

    async fn connect(
        &self,
        id: &str,
        network: &str,
        aliases: &[String],
    ) -> Result<(), EngineError> {
        self.docker
            .connect_network(
                network,
                bollard::models::NetworkConnectRequest {
                    container: id.to_owned(),
                    endpoint_config: Some(EndpointSettings {
                        aliases: Some(aliases.to_vec()),
                        ..EndpointSettings::default()
                    }),
                },
            )
            .await
            .map_err(error)
    }

    async fn disconnect(&self, id: &str, network: &str) -> Result<(), EngineError> {
        self.docker
            .disconnect_network(
                network,
                bollard::models::NetworkDisconnectRequest {
                    container: id.to_owned(),
                    force: Some(false),
                },
            )
            .await
            .map_err(error)
    }

    async fn rejoin(
        &self,
        id: &str,
        network: &str,
        aliases: &[String],
    ) -> Result<Option<String>, EngineError> {
        // An endpoint's names are fixed when it joins, so it joins again. Pinned to its IPv4
        // address (Docker 25 and later take one on any user-defined network), it keeps its open
        // connections; its link-layer address changes, and so would an IPv6 one.
        let before = Engine::inspect(self, id, network).await?.ip;
        self.docker
            .disconnect_network(
                network,
                bollard::models::NetworkDisconnectRequest {
                    container: id.to_owned(),
                    force: Some(false),
                },
            )
            .await
            .map_err(error)?;
        let join = |pinned: Option<&String>| bollard::models::NetworkConnectRequest {
            container: id.to_owned(),
            endpoint_config: Some(EndpointSettings {
                aliases: Some(aliases.to_vec()),
                ipam_config: pinned.map(|ip| bollard::models::EndpointIpamConfig {
                    ipv4_address: Some(ip.clone()),
                    ..bollard::models::EndpointIpamConfig::default()
                }),
                ..EndpointSettings::default()
            }),
        };
        let pinned = self
            .docker
            .connect_network(network, join(before.as_ref()))
            .await;
        match pinned {
            Ok(()) => Ok(None),
            // Never left off its network: it joins at another address, which the caller reports.
            Err(refused) if before.is_some() => {
                tracing::warn!(
                    container = id,
                    network,
                    error = %refused,
                    "engine: the old address was refused; joining at another"
                );
                self.docker
                    .connect_network(network, join(None))
                    .await
                    .map_err(error)?;
                let now = Engine::inspect(self, id, network).await?.ip;
                Ok(Some(now.unwrap_or_default()))
            }
            Err(refused) => Err(error(refused)),
        }
    }

    async fn members(&self, network: &str) -> Result<Vec<Member>, EngineError> {
        let inspected = self
            .docker
            .inspect_network(network, None)
            .await
            .map_err(error)?;
        let mut members = Vec::new();
        for (id, endpoint) in inspected.containers.unwrap_or_default() {
            let container = match self.docker.inspect_container(&id, None).await {
                Ok(container) => container,
                // Gone since the network was read.
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => continue,
                Err(e) => return Err(error(e)),
            };
            let host = container.host_config.as_ref();
            let published = host.is_some_and(|h| h.publish_all_ports == Some(true))
                || host
                    .and_then(|h| h.port_bindings.as_ref())
                    .is_some_and(binds)
                || container
                    .network_settings
                    .as_ref()
                    .and_then(|n| n.ports.as_ref())
                    .is_some_and(binds);
            let name = endpoint
                .name
                .or(container.name.map(|n| n.trim_start_matches('/').to_owned()))
                .unwrap_or(id);
            members.push(Member { name, published });
        }
        members.sort();
        Ok(members)
    }

    async fn connect(
        &self,
        network: &str,
        container: &str,
        aliases: &[String],
    ) -> Result<(), EngineError> {
        let joined = self
            .docker
            .connect_network(
                network,
                NetworkConnectRequest {
                    container: container.to_owned(),
                    endpoint_config: Some(EndpointSettings {
                        aliases: Some(aliases.to_vec()),
                        ..EndpointSettings::default()
                    }),
                },
            )
            .await;
        match joined {
            // Already on it: a running container's endpoint, or a made one's setting.
            Err(bollard::errors::Error::DockerResponseServerError { message, .. })
                if message.contains("already exists") =>
            {
                Ok(())
            }
            other => other.map_err(error),
        }
    }

    async fn disconnect(&self, network: &str, container: &str) -> Result<(), EngineError> {
        let left = self
            .docker
            .disconnect_network(
                network,
                NetworkDisconnectRequest {
                    container: container.to_owned(),
                    force: Some(false),
                },
            )
            .await;
        match left {
            Err(bollard::errors::Error::DockerResponseServerError { message, .. })
                if message.contains("is not connected") =>
            {
                Ok(())
            }
            other => other.map_err(error),
        }
    }

    async fn pull(&self, image: &str) -> Result<(), EngineError> {
        self.pull_with(image, None).await
    }

    async fn has_image(&self, image: &str) -> bool {
        self.docker.inspect_image(&engine_ref(image)).await.is_ok()
    }

    async fn pull_with(&self, image: &str, auth: Option<&PullAuth>) -> Result<(), EngineError> {
        if self.has_image(image).await {
            return Ok(());
        }
        // A local-mode image was built here: there is nothing to pull it from.
        if ever_one_node_proto::runtime::local_image_id(image).is_some() {
            return Err(EngineError::ImagePull(format!(
                "{image}: a local-mode image is not on this node (its build ran elsewhere, or a prune removed it)"
            )));
        }
        // The credential goes to the engine for this pull only (decision 19).
        let credentials = auth.map(|a| bollard::auth::DockerCredentials {
            username: Some(a.username.clone()),
            password: Some(a.secret.clone()),
            serveraddress: Some(a.registry.clone()),
            ..bollard::auth::DockerCredentials::default()
        });
        let mut stream = self.docker.create_image(
            Some(CreateImageOptionsBuilder::new().from_image(image).build()),
            None,
            credentials,
        );
        while let Some(step) = stream.next().await {
            step.map_err(|e| EngineError::ImagePull(format!("{image}: {e}")))?;
        }
        Ok(())
    }

    async fn inspect(&self, id: &str, network: &str) -> Result<Inspected, EngineError> {
        let found = self
            .docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(error)?;
        let endpoint = found
            .network_settings
            .as_ref()
            .and_then(|n| n.networks.as_ref())
            .and_then(|networks| networks.get(network))
            .cloned();
        Ok(Inspected {
            restarts: found
                .restart_count
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0),
            oom_killed: found
                .state
                .as_ref()
                .and_then(|s| s.oom_killed)
                .unwrap_or(false),
            ip: endpoint
                .as_ref()
                .and_then(|e| e.ip_address.clone())
                .filter(|ip| !ip.is_empty()),
            aliases: endpoint.and_then(|e| e.aliases).unwrap_or_default(),
        })
    }

    async fn images(&self) -> Result<Vec<EngineImage>, EngineError> {
        let list = self
            .docker
            .list_images(Some(
                bollard::query_parameters::ListImagesOptionsBuilder::new().build(),
            ))
            .await
            .map_err(error)?;
        Ok(list
            .into_iter()
            .map(|i| EngineImage {
                id: i.id,
                references: i.repo_digests.into_iter().chain(i.repo_tags).collect(),
                created_s: i.created,
                size_bytes: u64::try_from(i.size).unwrap_or(0),
            })
            .collect())
    }

    async fn volumes(&self) -> Result<Vec<super::EngineVolume>, EngineError> {
        let list = self
            .docker
            .list_volumes(None::<bollard::query_parameters::ListVolumesOptions>)
            .await
            .map_err(error)?;
        Ok(list
            .volumes
            .unwrap_or_default()
            .into_iter()
            .map(volume_of)
            .collect())
    }

    async fn create_volume(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<super::EngineVolume, EngineError> {
        // The engine answers an existing volume of the same name and driver as it is.
        let made = self
            .docker
            .create_volume(bollard::models::VolumeCreateRequest {
                name: Some(name.to_owned()),
                driver: Some("local".to_owned()),
                labels: Some(labels.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
                ..bollard::models::VolumeCreateRequest::default()
            })
            .await
            .map_err(error)?;
        Ok(volume_of(made))
    }

    async fn create_bound_volume(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
        device: &str,
    ) -> Result<super::EngineVolume, EngineError> {
        let made = self
            .docker
            .create_volume(bollard::models::VolumeCreateRequest {
                name: Some(name.to_owned()),
                driver: Some("local".to_owned()),
                driver_opts: Some(HashMap::from([
                    ("type".to_owned(), "none".to_owned()),
                    ("o".to_owned(), "bind".to_owned()),
                    ("device".to_owned(), device.to_owned()),
                ])),
                labels: Some(labels.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
                ..bollard::models::VolumeCreateRequest::default()
            })
            .await
            .map_err(error)?;
        Ok(volume_of(made))
    }

    async fn remove_volume(&self, name: &str) -> Result<(), EngineError> {
        self.docker
            .remove_volume(name, None::<bollard::query_parameters::RemoveVolumeOptions>)
            .await
            .map_err(error)
    }

    async fn volume_users(&self, name: &str) -> Result<Vec<String>, EngineError> {
        let running = self
            .docker
            .list_containers(Some(ListContainersOptionsBuilder::new().all(false).build()))
            .await
            .map_err(error)?;
        Ok(running
            .into_iter()
            .filter(|c| {
                c.mounts
                    .iter()
                    .flatten()
                    .any(|m| m.name.as_deref() == Some(name))
            })
            .filter_map(|c| c.names.and_then(|n| n.into_iter().next()))
            .map(|n| n.trim_start_matches('/').to_owned())
            .collect())
    }

    async fn run_once(&self, spec: &super::OneShot) -> Result<super::OneShotOutput, EngineError> {
        let (read_bps, write_bps, read_iops, write_iops) = blkio(&spec.throttles);
        let (entrypoint, cmd) = one_shot_argv(&spec.command);
        let body = ContainerCreateBody {
            image: Some(engine_ref(&spec.image)),
            entrypoint,
            cmd,
            labels: Some(
                spec.labels
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
            user: spec.user.clone(),
            open_stdin: spec.stdin.is_some().then_some(true),
            stdin_once: spec.stdin.is_some().then_some(true),
            attach_stdin: spec.stdin.is_some().then_some(true),
            host_config: Some(HostConfig {
                privileged: Some(spec.privileged),
                pid_mode: spec.host_pid.then(|| "host".to_owned()),
                binds: Some(spec.binds.clone()),
                network_mode: Some("none".to_owned()),
                blkio_device_read_bps: read_bps,
                blkio_device_write_bps: write_bps,
                blkio_device_read_iops: read_iops,
                blkio_device_write_iops: write_iops,
                ..HostConfig::default()
            }),
            ..ContainerCreateBody::default()
        };
        let id = self
            .docker
            .create_container(
                None::<bollard::query_parameters::CreateContainerOptions>,
                body,
            )
            .await
            .map_err(error)?
            .id;
        let ran = self.run_to_end(&id, spec.stdin.as_ref()).await;
        // Whatever happened, the container goes.
        let _ = self
            .docker
            .remove_container(
                &id,
                Some(RemoveContainerOptionsBuilder::new().force(true).build()),
            )
            .await;
        ran
    }

    async fn data_root(&self) -> Result<Option<String>, EngineError> {
        Ok(self.docker.info().await.map_err(error)?.docker_root_dir)
    }

    async fn load_image(&self, tar: &Path, reference: &str) -> Result<String, EngineError> {
        let file = tokio::fs::File::open(tar)
            .await
            .map_err(|e| EngineError::Refused(format!("{}: {e}", tar.display())))?;
        let mut stream = self.docker.import_image_stream(
            bollard::query_parameters::ImportImageOptionsBuilder::new()
                .quiet(true)
                .build(),
            tokio_util::io::ReaderStream::new(file),
            None,
        );
        while let Some(step) = stream.next().await {
            let info = step.map_err(error)?;
            if let Some(why) = info.error_detail.and_then(|d| d.message) {
                return Err(EngineError::Refused(why));
            }
        }
        let found = self.docker.inspect_image(reference).await.map_err(error)?;
        found
            .id
            .ok_or_else(|| EngineError::Refused(format!("{reference}: loaded without an id")))
    }

    async fn remove_image(&self, id: &str) -> Result<(), EngineError> {
        self.docker
            .remove_image(
                id,
                None::<bollard::query_parameters::RemoveImageOptions>,
                None,
            )
            .await
            .map(|_| ())
            .map_err(error)
    }

    async fn logs(
        &self,
        id: &str,
        since_s: Option<u64>,
        tail: Option<u32>,
    ) -> Result<Vec<EngineLog>, EngineError> {
        let options = bollard::query_parameters::LogsOptions {
            stdout: true,
            stderr: true,
            timestamps: true,
            since: since_s.and_then(|s| i32::try_from(s).ok()).unwrap_or(0),
            tail: tail.map_or_else(|| "all".to_owned(), |t| t.to_string()),
            ..bollard::query_parameters::LogsOptions::default()
        };
        let mut stream = self.docker.logs(id, Some(options));
        let mut out = Vec::new();
        while let Some(frame) = stream.next().await {
            let (stderr, bytes) = match frame.map_err(error)? {
                bollard::container::LogOutput::StdErr { message } => (true, message),
                bollard::container::LogOutput::StdOut { message }
                | bollard::container::LogOutput::Console { message } => (false, message),
                bollard::container::LogOutput::StdIn { .. } => continue,
            };
            for line in String::from_utf8_lossy(&bytes).lines() {
                let Some((ts, text)) = line.split_once(' ') else {
                    continue;
                };
                if let Some(at_ns) = super::parse_timestamp(ts) {
                    out.push(EngineLog {
                        at_ns,
                        stderr,
                        text: text.to_owned(),
                    });
                }
            }
            if out.len() >= ever_one_node_proto::runtime::LogRange::MAX as usize * 2 {
                break;
            }
        }
        // Podman sends a container's standard output before its standard error: the
        // timestamps give the order.
        out.sort_by_key(|l| l.at_ns);
        Ok(out)
    }

    async fn image_user(&self, image: &str) -> Result<Option<String>, EngineError> {
        let found = self
            .docker
            .inspect_image(&engine_ref(image))
            .await
            .map_err(error)?;
        Ok(found.config.and_then(|c| c.user).filter(|u| !u.is_empty()))
    }

    async fn probe(&self, container: &Container, ip: Option<&str>, probe: &ProbeSpec) -> bool {
        let timeout = std::time::Duration::from_secs(u64::from(probe.timeout_s.max(1)));
        match probe.kind {
            ProbeKind::Tcp | ProbeKind::Http => {
                let (Some(ip), Some(port)) = (ip, probe.port) else {
                    return false;
                };
                let addr = format!("{ip}:{port}");
                if probe.kind == ProbeKind::Tcp {
                    super::tcp_check(&addr, timeout).await
                } else {
                    let path = probe.path.as_deref().unwrap_or("/");
                    super::http_check(&addr, ip, path, timeout).await
                }
            }
            ProbeKind::Exec => {
                tokio::time::timeout(timeout, self.exec_ok(&container.id, &probe.command))
                    .await
                    .unwrap_or(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_node_proto::runtime::{Limits, Restart};

    use super::{DockerEngine, exit_code, one_shot_argv, signal_shot};
    use crate::engine::ContainerSpec;

    /// A one-shot's command replaces its image's entrypoint (the node image's is `ever-node`): the
    /// first word is the program, the rest its arguments.
    #[test]
    fn a_one_shot_runs_its_whole_command_whatever_the_entrypoint() {
        let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            one_shot_argv(&words(&["ever-node", "volume-helper", "--host-ns", "{}"])),
            (
                Some(words(&["ever-node"])),
                Some(words(&["volume-helper", "--host-ns", "{}"]))
            )
        );
        assert_eq!(
            one_shot_argv(&words(&["sh"])),
            (Some(words(&["sh"])), Some(vec![]))
        );
        assert_eq!(one_shot_argv(&[]), (None, None));
    }

    #[test]
    fn a_spec_becomes_the_engines_body_with_limits_and_its_network() {
        let spec = ContainerSpec {
            name: "ever-res_a-web-0-01jxyz".into(),
            image: "ghcr.io/acme/web@sha256:abc".into(),
            entrypoint: vec![],
            args: vec!["serve".into()],
            env: BTreeMap::from([("PORT".into(), "8080".into())]),
            labels: BTreeMap::from([("ever.managed".into(), "true".into())]),
            network: "ever-prj_1-prod".into(),
            alias: "web".into(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: Some("10001".into()),
            limits: Limits {
                cpu_millis: 500,
                memory_mib: 256,
                pids: None,
                gpu: None,
            },
            restart: Restart::Always,
            runtime: ever_one_node_proto::runtime::RuntimeSpec::default(),
            throttles: Vec::new(),
            mounts: vec![],
        };
        let body = DockerEngine::body(&spec);
        let host = body.host_config.unwrap();
        assert_eq!(host.memory, Some(256 * 1024 * 1024));
        assert_eq!(host.nano_cpus, Some(500_000_000));
        assert_eq!(host.pids_limit, Some(4096));
        assert_eq!(host.network_mode.as_deref(), Some("ever-prj_1-prod"));
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges:true".to_owned()])
        );
        assert_eq!(body.env, Some(vec!["PORT=8080".to_owned()]));
        assert_eq!(body.cmd, Some(vec!["serve".to_owned()]));
        assert!(body.entrypoint.is_none(), "the image's entrypoint");
        let endpoints = body.networking_config.unwrap().endpoints_config.unwrap();
        assert_eq!(
            endpoints["ever-prj_1-prod"].aliases,
            Some(vec!["web".to_owned()])
        );
    }

    /// The edge's container: the host's network without aliases, its directories bound.
    #[test]
    fn the_host_network_has_no_aliases_and_mounts_are_bound() {
        let spec = ContainerSpec {
            name: "ever-edge".into(),
            image: "caddy@sha256:abc".into(),
            entrypoint: vec!["caddy".into()],
            args: vec!["run".into()],
            env: BTreeMap::new(),
            labels: BTreeMap::new(),
            network: crate::engine::HOST_NETWORK.into(),
            alias: String::new(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: None,
            limits: Limits::default(),
            restart: Restart::Always,
            throttles: Vec::new(),
            mounts: vec![
                crate::engine::Mount {
                    source: "/run/ever-edge".into(),
                    target: "/run/ever-edge".into(),
                    read_only: false,
                },
                crate::engine::Mount {
                    source: "edge-data".into(),
                    target: "/data".into(),
                    read_only: true,
                },
            ],
            runtime: ever_one_node_proto::runtime::RuntimeSpec::default(),
        };
        let body = DockerEngine::body(&spec);
        let host = body.host_config.unwrap();
        assert_eq!(host.network_mode.as_deref(), Some("host"));
        assert_eq!(
            host.binds,
            Some(vec![
                "/run/ever-edge:/run/ever-edge".to_owned(),
                "edge-data:/data:ro".to_owned()
            ])
        );
        let endpoints = body.networking_config.unwrap().endpoints_config.unwrap();
        assert!(endpoints.is_empty());
    }

    /// A run without a network (`no_network`, H19): the `none` network, with no alias (Docker
    /// refuses network-scoped aliases there).
    #[test]
    fn no_network_has_no_aliases() {
        let spec = ContainerSpec {
            name: "ever-run-1".into(),
            image: "busybox@sha256:abc".into(),
            entrypoint: Vec::new(),
            args: vec!["true".into()],
            env: BTreeMap::new(),
            labels: BTreeMap::new(),
            network: crate::engine::NO_NETWORK.into(),
            alias: "web".into(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: None,
            limits: Limits::default(),
            restart: Restart::Never,
            throttles: Vec::new(),
            mounts: Vec::new(),
            runtime: ever_one_node_proto::runtime::RuntimeSpec::default(),
        };
        let body = DockerEngine::body(&spec);
        assert_eq!(
            body.host_config.unwrap().network_mode.as_deref(),
            Some("none")
        );
        let endpoints = body.networking_config.unwrap().endpoints_config.unwrap();
        assert!(endpoints.is_empty(), "{endpoints:?}");
    }

    #[test]
    fn the_exit_code_is_read_from_the_status() {
        assert_eq!(exit_code("Exited (137) 3 minutes ago"), Some(137));
        assert_eq!(exit_code("Up 2 hours"), None);
    }

    /// The sandbox smoke (A-H05-1 in part): the reconcile on a real engine, scoped to its own
    /// workload. Runs when `ONE_ENGINE_SOCKET` names the engine's socket (a Linux container with
    /// the host's socket mounted); without it the test passes doing nothing.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one story on a real engine: create, probe, restart, scale, destroy"
    )]
    async fn the_reconcile_runs_on_a_real_engine() {
        use std::sync::Arc;

        use ever_one_node_proto::runtime::{
            NodeState, ProbeKind, ProbeSpec, ProcessSpec, network_name,
        };

        use crate::engine::Engine as _;
        use crate::workloads::Workloads;

        let Ok(socket) = std::env::var("ONE_ENGINE_SOCKET") else {
            return;
        };
        let engine = Arc::new(DockerEngine::connect(std::path::Path::new(&socket)).unwrap());
        let w = Workloads::new(engine.clone(), None);
        let run = ulid::Ulid::new().to_string().to_lowercase();
        let project = format!("prj_{}", &run[14..]);
        let mut sleeper = ProcessSpec {
            volumes: Vec::new(),
            workspace: "ws_smoke".into(),
            project: project.clone(),
            environment: "smoke".into(),
            resource: format!("res_{}", &run[14..]),
            process: "sleeper".into(),
            release: String::new(),
            template: Some("aaaaaaaaaaaa".into()),
            spec_hash: None,
            image: "busybox:1.36".into(),
            command: vec!["sleep".into(), "300".into()],
            args: vec![],
            env: BTreeMap::from([("A".into(), "1".into())]),
            ports: vec![],
            limits: Limits {
                cpu_millis: 200,
                memory_mib: 32,
                pids: None,
                gpu: None,
            },
            restart: Restart::Always,
            user: None,
            replicas: 2,
            network: network_name(&project, "smoke"),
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
        };
        let scope = vec![sleeper.scope()];
        let state = |generation: u64, processes: Vec<ProcessSpec>| NodeState {
            inline_volumes: Vec::new(),
            jobs: Vec::new(),
            volumes: Vec::new(),
            generation,
            networks: vec![],
            processes,
            keep_images: vec![],
            scope: Some(scope.clone()),
        };
        let running = |o: &ever_one_node_proto::runtime::NodeObserved| {
            o.containers.iter().filter(|c| c.state == "running").count()
        };

        w.apply(&state(1, vec![sleeper.clone()])).await.unwrap();
        let seen = w.observe(Some(&scope)).await.unwrap();
        assert_eq!(running(&seen), 2, "{seen:?}");
        let inspected = engine
            .docker
            .inspect_container(&sleeper.container_name(0), None)
            .await
            .unwrap();
        let host = inspected.host_config.unwrap();
        assert_eq!(host.memory, Some(32 * 1024 * 1024));
        // Attached to its project-environment network (Docker says so in the network mode,
        // Podman in the container's networks).
        let attached = inspected
            .network_settings
            .and_then(|n| n.networks)
            .is_some_and(|n| n.contains_key(&sleeper.network));
        assert!(
            attached || host.network_mode.as_deref() == Some(sleeper.network.as_str()),
            "{:?}",
            host.network_mode
        );
        assert!(
            engine
                .networks()
                .await
                .unwrap()
                .iter()
                .any(|n| n.name == sleeper.network)
        );

        // Probes through the engine (exec): a passing readiness check makes the replicas ready,
        // a failing liveness check restarts one (after its threshold, one failure here).
        let exec = |command: &str| ProbeSpec {
            kind: ProbeKind::Exec,
            port: None,
            path: None,
            command: vec!["sh".into(), "-c".into(), command.into()],
            period_s: 1,
            timeout_s: 10,
            failure_threshold: 1,
        };
        sleeper.readiness = Some(exec("true"));
        w.apply(&state(2, vec![sleeper.clone()])).await.unwrap();
        w.supervise(0, true).await.unwrap();
        let seen = w.observe(Some(&scope)).await.unwrap();
        assert!(
            seen.containers.iter().all(|c| c.ready == Some(true)),
            "{seen:?}"
        );
        sleeper.liveness = Some(exec("false"));
        w.apply(&state(3, vec![sleeper.clone()])).await.unwrap();
        w.supervise(0, true).await.unwrap();
        let restarted = w.observe(Some(&scope)).await.unwrap();
        assert!(
            restarted.containers.iter().all(|c| c.restarts == 1),
            "{restarted:?}"
        );
        sleeper.liveness = None;
        sleeper.readiness = None;
        w.apply(&state(4, vec![sleeper.clone()])).await.unwrap();

        // One replica fewer keeps the first; then the workload goes, and its network with it.
        sleeper.replicas = 1;
        let plan = w.apply(&state(5, vec![sleeper.clone()])).await.unwrap();
        assert_eq!(plan.remove, [sleeper.container_name(1)]);
        assert_eq!(running(&w.observe(Some(&scope)).await.unwrap()), 1);
        w.apply(&state(6, vec![])).await.unwrap();
        assert!(w.observe(Some(&scope)).await.unwrap().containers.is_empty());
        assert!(
            !engine
                .networks()
                .await
                .unwrap()
                .iter()
                .any(|n| n.name == sleeper.network)
        );
    }

    /// A-H05-18 on a real engine (spec 026 / H05 decision 5; CI's `node-sandbox` job sets
    /// `EVER_ONE_IMAGE_IT` to an image with bash, perl and getent): replicas made before their
    /// processes answered on their resources' hosts join their environment's network again by
    /// them and keep their container, their start and their address; another resource's
    /// container there resolves a database's URL host and an app's `internal_host`, and a
    /// connection it opened before goes on after; a new replica answers by its host from its
    /// start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(
        clippy::too_many_lines,
        reason = "one story on a real engine: made, moved, resolved, removed"
    )]
    async fn replicas_answer_on_their_hosts_on_a_real_engine() {
        use std::sync::Arc;
        use std::time::Duration;

        use ever_one_node_proto::runtime::{NodeState, ProcessSpec, network_name};

        use crate::engine::Engine as _;
        use crate::workloads::Workloads;

        /// A shell command that holds in the container within 30 s.
        async fn holds(engine: &DockerEngine, id: &str, command: &str) -> bool {
            let argv = ["bash".to_owned(), "-c".to_owned(), command.to_owned()];
            for _ in 0..60 {
                if engine.exec_ok(id, &argv).await {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            false
        }

        /// An echo server on 5432: each line comes back as `got: <line>`.
        const SERVER: &str = r#"exec perl -MIO::Socket::INET -e 'alarm 600; my $s = IO::Socket::INET->new(LocalPort => 5432, Listen => 5, ReuseAddr => 1) or die "listen: $!"; while (my $c = $s->accept) { $c->autoflush(1); while (my $l = <$c>) { print $c "got: $l" } }'"#;
        /// A client that opens one connection to `db`, says one line, waits for `/tmp/go`, then
        /// says another on the same connection; the answers go in `/tmp/got`.
        const CLIENT: &str = r#"until (exec 3<>/dev/tcp/db/5432) 2>/dev/null; do sleep 0.2; done
exec 3<>/dev/tcp/db/5432
echo one >&3; read -r a <&3; echo "$a" > /tmp/got
until [ -e /tmp/go ]; do sleep 0.2; done
echo two >&3; read -r b <&3; echo "$b" >> /tmp/got
exec sleep 600"#;

        let Ok(image) = std::env::var("EVER_ONE_IMAGE_IT") else {
            return;
        };
        let engine =
            Arc::new(DockerEngine::connect(std::path::Path::new("/var/run/docker.sock")).unwrap());
        let w = Workloads::new(engine.clone(), None);
        let run = ulid::Ulid::new().to_string().to_lowercase();
        let project = format!("prj_{}", &run[14..]);
        let network = network_name(&project, "it");
        let process = |name: &str, script: &str| ProcessSpec {
            volumes: Vec::new(),
            workspace: "ws_it".into(),
            project: project.clone(),
            environment: "it".into(),
            resource: format!("res_{name}_{}", &run[14..]),
            process: name.into(),
            release: String::new(),
            template: Some("aaaaaaaaaaaa".into()),
            spec_hash: None,
            image: image.clone(),
            command: vec!["bash".into(), "-c".into(), script.into()],
            args: vec![],
            env: BTreeMap::new(),
            ports: vec![],
            limits: Limits {
                cpu_millis: 200,
                memory_mib: 64,
                pids: None,
                gpu: None,
            },
            restart: Restart::Never,
            user: None,
            replicas: 1,
            network: network.clone(),
            aliases: Vec::new(),
            extra_networks: Vec::new(),
            app_aliases: Vec::new(),
            app_only: false,
            readiness: None,
            liveness: None,
            runtime: None,
            rollout: None,
            stop_grace_s: None,
            depends_on: Vec::new(),
            secret_env: Vec::new(),
            metrics: None,
            files: Vec::new(),
        };
        let (db, web, api) = (
            process("db", SERVER),
            process("web", "exec sleep 600"),
            process("api", CLIENT),
        );
        let scope = vec![db.scope(), web.scope(), api.scope()];
        let state = |generation: u64, processes: Vec<ProcessSpec>| NodeState {
            inline_volumes: Vec::new(),
            jobs: Vec::new(),
            volumes: Vec::new(),
            generation,
            networks: vec![],
            processes,
            keep_images: vec![],
            scope: Some(scope.clone()),
        };
        let id_of = |name: String| {
            let engine = engine.clone();
            async move {
                engine
                    .containers()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|c| c.name == name)
                    .map(|c| c.id)
                    .unwrap()
            }
        };
        let started = |id: String| {
            let engine = engine.clone();
            async move {
                engine
                    .docker
                    .inspect_container(&id, None)
                    .await
                    .unwrap()
                    .state
                    .and_then(|s| s.started_at)
            }
        };

        w.apply(&state(1, vec![db.clone(), web.clone(), api.clone()]))
            .await
            .unwrap();
        let client = id_of(api.container_name(0)).await;
        assert!(
            holds(&engine, &client, "grep -qx 'got: one' /tmp/got").await,
            "the client never reached the database"
        );
        let (main, shop) = ("main.it.internal", "shop.it.internal");
        assert!(
            !engine
                .exec_ok(
                    &client,
                    &["getent".to_owned(), "hosts".to_owned(), main.to_owned()]
                )
                .await
        );
        let database = id_of(db.container_name(0)).await;
        let began = started(database.clone()).await;
        let address = engine.inspect(&database, &network).await.unwrap().ip;
        assert!(address.is_some());

        // The database answers on its URL host and the app on its `internal_host`; the app's
        // second replica is new.
        let mut db_named = db.clone();
        db_named.aliases = vec![main.into()];
        let mut web_named = web.clone();
        web_named.aliases = vec![shop.into()];
        web_named.replicas = 2;
        let wanted = vec![db_named, web_named.clone(), api.clone()];
        let plan = w.apply(&state(2, wanted.clone())).await.unwrap();
        assert_eq!(plan.create, [web_named.container_name(1)], "{plan:?}");
        assert!(plan.remove.is_empty(), "{plan:?}");
        let mut moved: Vec<(String, Option<String>)> = plan
            .rejoined
            .iter()
            .map(|r| (r.container.clone(), r.new_address.clone()))
            .collect();
        moved.sort();
        let mut expected = [(db.container_name(0), None), (web.container_name(0), None)];
        expected.sort();
        assert_eq!(moved, expected, "the engine kept their addresses");
        assert_eq!(id_of(db.container_name(0)).await, database, "not replaced");
        assert_eq!(started(database.clone()).await, began, "not restarted");
        let now = engine.inspect(&database, &network).await.unwrap();
        assert_eq!(now.ip, address);
        assert!(now.aliases.iter().any(|a| a == main), "{:?}", now.aliases);
        let fresh = id_of(web_named.container_name(1)).await;
        let fresh = engine.inspect(&fresh, &network).await.unwrap();
        assert!(
            fresh.aliases.iter().any(|a| a == shop),
            "{:?}",
            fresh.aliases
        );

        // Another resource's container resolves both hosts, the database's at its address, and
        // the connection it opened before the move goes on.
        let at = address.unwrap_or_default();
        assert!(
            holds(
                &engine,
                &client,
                &format!("getent hosts {main} | grep -q '^{at} '")
            )
            .await,
            "{main} does not resolve to {at}"
        );
        assert!(holds(&engine, &client, &format!("getent hosts {shop}")).await);
        assert!(holds(&engine, &client, "touch /tmp/go").await);
        assert!(
            holds(&engine, &client, "grep -qx 'got: two' /tmp/got").await,
            "the open connection ended"
        );

        // Nothing to do again; then everything goes, and the network with it.
        let again = w.apply(&state(3, wanted)).await.unwrap();
        assert!(again.is_empty(), "{again:?}");
        w.apply(&state(4, vec![])).await.unwrap();
        assert!(w.observe(Some(&scope)).await.unwrap().containers.is_empty());
    }

    /// A-H05-11 and A-H05-14 at the engine's door: every capability dropped and only the
    /// asked ones added back, `no-new-privileges`, memory reserved at half the limit, GPUs by
    /// device request, and each typed option in the create body.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one spec with every field, then one assertion per typed option"
    )]
    fn the_security_defaults_and_every_typed_option_reach_the_body() {
        use ever_one_node_proto::runtime::{Gpu, RuntimeSpec, Scratch, Tmpfs, UlimitSpec};

        let spec = ContainerSpec {
            name: "ever-res_a-web-0-abc".into(),
            image: "ghcr.io/acme/web@sha256:abc".into(),
            entrypoint: vec![],
            args: vec![],
            env: BTreeMap::new(),
            labels: BTreeMap::new(),
            network: "ever-prj_1-prod".into(),
            alias: "web".into(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: None,
            limits: Limits {
                cpu_millis: 0,
                memory_mib: 512,
                pids: Some(100),
                gpu: Some(Gpu::Count(2)),
            },
            restart: Restart::OnFailure,
            runtime: RuntimeSpec {
                cap_add: vec!["NET_BIND_SERVICE".into()],
                sysctls: BTreeMap::from([("net.core.somaxconn".into(), "1024".into())]),
                devices: vec!["/dev/fuse".into(), "/dev/sda:/dev/xvda:r".into()],
                shm_mib: Some(64),
                tmpfs: vec![
                    Tmpfs {
                        path: "/scratch".into(),
                        size_mib: 16,
                        ..Tmpfs::default()
                    },
                    Tmpfs {
                        path: "/run/app".into(),
                        size_mib: 4,
                        uid: Some(1000),
                        gid: Some(2000),
                        mode: Some(0o750),
                    },
                ],
                scratch: vec![Scratch {
                    path: "/cache".into(),
                    size_mib: 100,
                }],
                init: Some(true),
                stop_signal: Some("SIGQUIT".into()),
                hostname: Some("web-1".into()),
                extra_hosts: vec!["db:10.0.0.5".into()],
                ulimits: BTreeMap::from([(
                    "nofile".into(),
                    UlimitSpec {
                        soft: 1024,
                        hard: 4096,
                    },
                )]),
                read_only_root: Some(true),
                privileged: true,
            },
            throttles: Vec::new(),
            mounts: vec![],
        };
        let body = DockerEngine::body(&spec);
        let host = body.host_config.clone().unwrap();
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_owned()]));
        assert_eq!(host.cap_add, Some(vec!["NET_BIND_SERVICE".to_owned()]));
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges:true".to_owned()])
        );
        assert_eq!(host.memory_reservation, Some(256 * 1024 * 1024));
        assert_eq!(host.pids_limit, Some(100));
        let gpus = host.device_requests.unwrap();
        assert_eq!(
            (gpus[0].count, gpus[0].capabilities.clone()),
            (Some(2), Some(vec![vec!["gpu".to_owned()]]))
        );
        assert_eq!(host.sysctls.unwrap()["net.core.somaxconn"], "1024");
        let devices = host.devices.unwrap();
        assert_eq!(
            (
                devices[0].path_in_container.as_deref(),
                devices[1].path_in_container.as_deref(),
                devices[1].cgroup_permissions.as_deref()
            ),
            (Some("/dev/fuse"), Some("/dev/xvda"), Some("r"))
        );
        assert_eq!(host.shm_size, Some(64 * 1024 * 1024));
        let tmpfs = host.tmpfs.unwrap();
        assert_eq!(tmpfs["/scratch"], "size=16m");
        assert_eq!(tmpfs["/run/app"], "size=4m,uid=1000,gid=2000,mode=750");
        // Scratch disk is an anonymous volume, never a host path (spec 034 / H13).
        assert_eq!(body.volumes, Some(vec!["/cache".to_owned()]));
        assert_eq!(host.init, Some(true));
        assert_eq!(host.extra_hosts, Some(vec!["db:10.0.0.5".to_owned()]));
        let ulimit = &host.ulimits.unwrap()[0];
        assert_eq!(
            (ulimit.name.as_deref(), ulimit.soft, ulimit.hard),
            (Some("nofile"), Some(1024), Some(4096))
        );
        assert_eq!(host.readonly_rootfs, Some(true));
        assert_eq!(host.privileged, Some(true));
        assert_eq!(body.hostname.as_deref(), Some("web-1"));
        assert_eq!(body.stop_signal.as_deref(), Some("SIGQUIT"));
        // No host namespaces, ever.
        assert!(host.pid_mode.is_none() && host.ipc_mode.is_none());
        assert_eq!(host.network_mode.as_deref(), Some("ever-prj_1-prod"));
    }

    /// A-H05-11 and A-H05-14 on a real engine (`ONE_ENGINE_SOCKET`): the defaults and each typed
    /// option, read back from the engine's own view of the container.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one container, each option checked from inside it"
    )]
    async fn the_defaults_and_options_appear_on_a_real_container() {
        use std::collections::BTreeMap;

        use ever_one_node_proto::runtime::{RuntimeSpec, Tmpfs, UlimitSpec};

        use crate::engine::{ContainerSpec, Engine as _};

        let Ok(socket) = std::env::var("ONE_ENGINE_SOCKET") else {
            return;
        };
        let engine = DockerEngine::connect(std::path::Path::new(&socket)).unwrap();
        let run = ulid::Ulid::new().to_string().to_lowercase();
        let network = format!("ever-opt-{}", &run[16..]);
        let labels = BTreeMap::from([("ever.managed".to_owned(), "true".to_owned())]);
        let net = engine
            .create_network(&network, &labels, false)
            .await
            .unwrap();
        engine.pull("busybox:1.36").await.unwrap();
        let spec = ContainerSpec {
            name: format!("ever-opt-{}", &run[16..]),
            image: "busybox:1.36".into(),
            entrypoint: vec!["sleep".into(), "300".into()],
            args: vec![],
            env: BTreeMap::new(),
            labels,
            network: network.clone(),
            alias: "opt".into(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: Some("65534".into()),
            limits: Limits {
                cpu_millis: 0,
                memory_mib: 64,
                pids: None,
                gpu: None,
            },
            restart: Restart::Never,
            runtime: RuntimeSpec {
                cap_add: vec!["NET_BIND_SERVICE".into()],
                sysctls: BTreeMap::from([("net.core.somaxconn".into(), "1024".into())]),
                shm_mib: Some(32),
                tmpfs: vec![Tmpfs {
                    path: "/scratch".into(),
                    size_mib: 8,
                    ..Tmpfs::default()
                }],
                init: Some(true),
                stop_signal: Some("SIGINT".into()),
                hostname: Some("opt-1".into()),
                extra_hosts: vec!["db:10.0.0.5".into()],
                ulimits: BTreeMap::from([(
                    "nofile".into(),
                    UlimitSpec {
                        soft: 512,
                        hard: 1024,
                    },
                )]),
                read_only_root: Some(true),
                ..RuntimeSpec::default()
            },
            throttles: Vec::new(),
            mounts: vec![],
        };
        let id = engine.create(&spec).await.unwrap();
        engine.start(&id).await.unwrap();
        let found = engine
            .docker
            .inspect_container(
                &id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .unwrap();
        let host = found.host_config.unwrap();
        let config = found.config.unwrap();
        // Each option as the process sees it, inside the container (the same proof on every
        // engine: Podman's inspection leaves some of them out).
        let mut failed = Vec::new();
        for (what, check) in [
            (
                "sysctl",
                "test \"$(cat /proc/sys/net/core/somaxconn)\" = 1024",
            ),
            ("shm", "df -m /dev/shm | tail -1 | awk '{exit !($2 == 32)}'"),
            ("tmpfs", "grep -q ' /scratch tmpfs ' /proc/mounts"),
            ("hosts", "grep -q '10.0.0.5[[:space:]]*db' /etc/hosts"),
            ("ulimit", "test \"$(ulimit -Hn)\" = 1024"),
            ("read-only", "! touch /probe-file 2>/dev/null"),
            ("hostname", "test \"$(hostname)\" = opt-1"),
            ("user", "test \"$(id -u)\" = 65534"),
            ("init", "test \"$(cat /proc/1/comm)\" != sleep"),
        ] {
            let command = vec!["sh".to_owned(), "-c".to_owned(), check.to_owned()];
            if !engine.exec_ok(&id, &command).await {
                failed.push(what);
            }
        }
        engine.stop(&id, 1).await.unwrap();
        engine.remove(&id).await.unwrap();
        engine.remove_network(&net).await.unwrap();

        // Every capability dropped: Docker says `ALL`, Podman lists its defaults one by one;
        // either way only the asked one is added back.
        let dropped = host.cap_drop.unwrap_or_default();
        assert!(
            dropped == ["ALL"]
                || ["CHOWN", "KILL", "SETUID", "SETGID"]
                    .iter()
                    .all(|c| dropped.iter().any(|d| d.trim_start_matches("CAP_") == *c)),
            "{dropped:?}"
        );
        assert!(
            !dropped
                .iter()
                .any(|d| d.trim_start_matches("CAP_") == "NET_BIND_SERVICE")
        );
        // Docker lists it as added; Podman, which lists what it dropped, simply does not drop it.
        let added = host
            .cap_add
            .unwrap_or_default()
            .iter()
            .any(|c| c.trim_start_matches("CAP_") == "NET_BIND_SERVICE");
        assert!(added || dropped != ["ALL"]);
        assert!(
            host.security_opt
                .unwrap_or_default()
                .iter()
                .any(|o| o.starts_with("no-new-privileges"))
        );
        assert_ne!(host.privileged, Some(true));
        assert!(failed.is_empty(), "not in the container: {failed:?}");
        // Docker keeps the name; Podman reports the number.
        assert!(
            matches!(config.stop_signal.as_deref(), Some("SIGINT" | "2")),
            "{:?}",
            config.stop_signal
        );
    }

    /// Decision 12 on a real engine (`ONE_ENGINE_SOCKET`): a container's lines come back in
    /// order with their stream and timestamp, and `since` and `tail` narrow them.
    #[tokio::test]
    async fn logs_are_read_from_a_real_container() {
        use std::collections::BTreeMap;

        use ever_one_node_proto::runtime::RuntimeSpec;

        use crate::engine::{ContainerSpec, Engine as _};

        let Ok(socket) = std::env::var("ONE_ENGINE_SOCKET") else {
            return;
        };
        let engine = DockerEngine::connect(std::path::Path::new(&socket)).unwrap();
        let run = ulid::Ulid::new().to_string().to_lowercase();
        let network = format!("ever-log-{}", &run[16..]);
        let labels = BTreeMap::from([("ever.managed".to_owned(), "true".to_owned())]);
        let net = engine
            .create_network(&network, &labels, false)
            .await
            .unwrap();
        engine.pull("busybox:1.36").await.unwrap();
        let spec = ContainerSpec {
            name: format!("ever-log-{}", &run[16..]),
            image: "busybox:1.36".into(),
            entrypoint: vec![
                "sh".into(),
                "-c".into(),
                "echo one; echo two >&2; echo three; sleep 300".into(),
            ],
            args: vec![],
            env: BTreeMap::new(),
            labels,
            network: network.clone(),
            alias: "log".into(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: None,
            limits: Limits::default(),
            restart: Restart::Never,
            runtime: RuntimeSpec::default(),
            throttles: Vec::new(),
            mounts: vec![],
        };
        let id = engine.create(&spec).await.unwrap();
        engine.start(&id).await.unwrap();
        let mut lines = Vec::new();
        for _ in 0..600 {
            lines = engine.logs(&id, None, None).await.unwrap();
            if lines.len() >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let tail = engine.logs(&id, None, Some(1)).await.unwrap();
        let later = engine
            .logs(&id, Some(lines[0].at_ns / 1_000_000_000 + 3600), None)
            .await
            .unwrap();
        engine.stop(&id, 1).await.unwrap();
        engine.remove(&id).await.unwrap();
        engine.remove_network(&net).await.unwrap();

        // Docker keeps the order the lines were written in; Podman's timestamps can put lines of
        // one instant in stream order. Either way every line is there, with its stream, in
        // time order.
        let mut texts: Vec<(&str, bool)> =
            lines.iter().map(|l| (l.text.as_str(), l.stderr)).collect();
        texts.sort_unstable();
        assert_eq!(texts, [("one", false), ("three", false), ("two", true)]);
        assert!(lines.windows(2).all(|w| w[0].at_ns <= w[1].at_ns));
        assert!(
            lines[0].at_ns > 1_700_000_000_000_000_000,
            "a real timestamp"
        );
        assert_eq!(tail.len(), 1);
        assert!(later.is_empty(), "nothing an hour from now");
    }

    /// Spec 040: where the agent runs in a container, a command run inside a replica is signalled
    /// from the agent's own image, as root, in the host's process namespace, with nothing mounted
    /// and no privilege beyond that; `KILL` only when asked, `TERM` otherwise.
    #[test]
    fn a_signal_reaches_the_hosts_process_from_the_agents_image() {
        let shot = signal_shot("ghcr.io/ever-co/one:1", 4242, "TERM");
        assert_eq!(shot.image, "ghcr.io/ever-co/one:1");
        assert_eq!(shot.command, ["sh", "-c", "kill -s TERM 4242"]);
        assert!(shot.host_pid && !shot.privileged);
        assert_eq!(shot.user.as_deref(), Some("0"));
        assert!(shot.binds.is_empty() && shot.stdin.is_none());
        assert_eq!(signal_shot("i", 7, "KILL").command[2], "kill -s KILL 7");
        assert_eq!(
            signal_shot("i", 7, "HUP").command[2],
            "kill -s TERM 7",
            "only TERM or KILL"
        );
    }

    /// Spec 089 / H68 decision 12 and A-H68-6 on a real engine (CI's `node-sandbox` job sets
    /// `EVER_ONE_IMAGE_IT` to an image with a shell): a helper added to a running app connects
    /// the app's web process, its portless worker and the database made for it to the app's own
    /// network where they run, and its removal disconnects them, each time with the same
    /// containers (nothing restarts). On it, the web process reaches its helper (the closed port
    /// refuses the connection, so it got there) and finds it by name; the helper and the worker
    /// reach the database by name; another app's web process in the same environment finds no
    /// helper by that name, and a connection to the helper's address is never refused by it (it
    /// never gets there). The app's network goes once nothing joins it, and with the app.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(
        clippy::too_many_lines,
        reason = "one story on a real engine: two apps and a database, four calls, the removal"
    )]
    async fn a_helper_is_reached_by_its_app_alone_on_a_real_engine() {
        use std::sync::Arc;

        use ever_one_node_proto::runtime::{
            NodeState, ProcessSpec, app_network_name, network_name,
        };

        use crate::engine::Engine as _;
        use crate::workloads::Workloads;

        let Ok(image) = std::env::var("EVER_ONE_IMAGE_IT") else {
            return;
        };
        let engine =
            Arc::new(DockerEngine::connect(std::path::Path::new("/var/run/docker.sock")).unwrap());
        let w = Workloads::new(engine.clone(), None);
        let run = ulid::Ulid::new().to_string().to_lowercase();
        let project = format!("prj_{}", &run[14..]);
        let (shop, shop_db, blog) = (
            format!("res_shop{}", &run[20..]),
            format!("res_shopdb{}", &run[20..]),
            format!("res_blog{}", &run[20..]),
        );
        let env = network_name(&project, "it");
        let app = app_network_name(&project, "it", "shop");
        let process = |resource: &str, name: &str, network: &str, extra: &[&str]| ProcessSpec {
            volumes: Vec::new(),
            workspace: "ws_it".into(),
            project: project.clone(),
            environment: "it".into(),
            resource: resource.to_owned(),
            process: name.to_owned(),
            release: String::new(),
            template: Some("bbbbbbbbbbbb".into()),
            spec_hash: None,
            image: image.clone(),
            command: vec!["sleep".into(), "300".into()],
            args: vec![],
            env: BTreeMap::new(),
            ports: vec![],
            limits: Limits {
                cpu_millis: 200,
                memory_mib: 64,
                pids: None,
                gpu: None,
            },
            restart: Restart::Always,
            user: None,
            replicas: 1,
            network: network.to_owned(),
            aliases: Vec::new(),
            extra_networks: extra.iter().map(|n| (*n).to_owned()).collect(),
            app_aliases: Vec::new(),
            app_only: false,
            readiness: None,
            liveness: None,
            runtime: None,
            rollout: None,
            stop_grace_s: Some(1),
            depends_on: Vec::new(),
            secret_env: Vec::new(),
            metrics: None,
            files: Vec::new(),
        };
        let shop_web = |extra: &[&str]| process(&shop, "web", &env, extra);
        let worker = |extra: &[&str]| process(&shop, "worker", &env, extra);
        let search = ProcessSpec {
            app_only: true,
            ..process(&shop, "search", &env, &[&app])
        };
        // The database answers on the app's network by the host of its URL too, as the node
        // compiles a database made for an app (`<resource>.<environment>.internal`).
        let host = "shop-db.it.internal".to_owned();
        let db = |extra: &[&str]| {
            let mut p = process(&shop_db, "db", &env, extra);
            if !extra.is_empty() {
                p.app_aliases = vec![host.clone()];
            }
            p
        };
        let blog_web = process(&blog, "web", &env, &[]);
        let scope = vec![shop_web(&[]).scope(), db(&[]).scope(), blog_web.scope()];
        let state = |generation: u64, processes: Vec<ProcessSpec>| NodeState {
            inline_volumes: Vec::new(),
            jobs: Vec::new(),
            volumes: Vec::new(),
            generation,
            networks: vec![],
            processes,
            keep_images: vec![],
            scope: Some(scope.clone()),
        };
        // Each container by name: its id and the networks it is on.
        let on = || async {
            engine
                .containers()
                .await
                .unwrap()
                .into_iter()
                .map(|c| (c.name, (c.id, c.networks)))
                .collect::<BTreeMap<String, (String, Vec<String>)>>()
        };
        let has_network = |name: &str| {
            let engine = engine.clone();
            let name = name.to_owned();
            async move {
                engine
                    .networks()
                    .await
                    .unwrap()
                    .iter()
                    .any(|n| n.name == name)
            }
        };
        let plain = || vec![shop_web(&[]), worker(&[]), db(&[]), blog_web.clone()];
        let with_helper = || {
            vec![
                shop_web(&[&app]),
                worker(&[&app]),
                search.clone(),
                db(&[&app]),
                blog_web.clone(),
            ]
        };
        let moved = [shop_web(&[]), worker(&[]), db(&[])].map(|p| p.container_name(0));

        // The app runs without a helper; then a helper is added.
        w.apply(&state(1, plain())).await.unwrap();
        let before = on().await;
        w.apply(&state(2, with_helper())).await.unwrap();
        let joined = on().await;
        let id = |p: &ProcessSpec| joined[&p.container_name(0)].0.clone();
        let helper = engine
            .inspect(&id(&search), &app)
            .await
            .unwrap()
            .ip
            .unwrap();
        let in_container = |p: &ProcessSpec, script: String| {
            let (engine, id) = (engine.clone(), id(p));
            async move {
                let command = vec!["bash".to_owned(), "-c".to_owned(), script];
                let exec = engine
                    .exec_start(&id, &command, &BTreeMap::new())
                    .await
                    .unwrap();
                for _ in 0..100 {
                    let state = engine.exec_state(&exec).await.unwrap();
                    if !state.running {
                        return state.output;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                panic!("the command in {id} did not end");
            }
        };
        let call = format!(
            "getent hosts search >/dev/null && echo named || echo unnamed; \
             timeout 3 bash -c 'echo > /dev/tcp/{helper}/7700' 2>&1; echo \"rc=$?\""
        );
        let from_app = in_container(&shop_web(&[]), call.clone()).await;
        let from_other = in_container(&blog_web, call).await;
        // The database by its process's name, and by the host of the URL the app is given.
        let to_db = format!(
            "getent hosts db >/dev/null && echo db-named || echo db-unnamed; \
             getent hosts {host} >/dev/null && echo host-named || echo host-unnamed; \
             timeout 3 bash -c 'echo > /dev/tcp/{host}/5432' 2>&1; echo \"rc=$?\""
        );
        let helper_to_db = in_container(&search, to_db.clone()).await;
        let worker_to_db = in_container(&worker(&[]), to_db).await;

        // The helper removed: the app's processes leave its network, which stays while the
        // database joins it and goes when the database leaves it too.
        w.apply(&state(
            3,
            vec![shop_web(&[]), worker(&[]), db(&[&app]), blog_web.clone()],
        ))
        .await
        .unwrap();
        let left_app = on().await;
        let kept_for_db = has_network(&app).await;
        w.apply(&state(4, plain())).await.unwrap();
        let left = on().await;
        let gone_with_db = !has_network(&app).await;
        // Decision 13: the app goes, with the database made for it, and its network with them;
        // the environment's network stays for the other app until it goes too.
        w.apply(&state(5, with_helper())).await.unwrap();
        w.apply(&state(6, vec![db(&[&app]), blog_web.clone()]))
            .await
            .unwrap();
        let after_shop = has_network(&app).await;
        w.apply(&state(7, vec![blog_web.clone()])).await.unwrap();
        let (after_db, env_after_db) = (has_network(&app).await, has_network(&env).await);
        w.apply(&state(8, vec![])).await.unwrap();
        let after_all = (has_network(&app).await, has_network(&env).await);

        for name in &moved {
            assert_eq!(joined[name].0, before[name].0, "{name} was replaced");
            assert_eq!(left[name].0, before[name].0, "{name} was replaced");
            assert_eq!(before[name].1, std::slice::from_ref(&env), "{name}");
            assert!(joined[name].1.contains(&app), "{name}: {joined:?}");
            assert_eq!(left[name].1, std::slice::from_ref(&env), "{name}");
        }
        for name in &moved[..2] {
            assert!(!left_app[name].1.contains(&app), "{name}: {left_app:?}");
        }
        assert!(kept_for_db, "the database still joins the app's network");
        assert!(gone_with_db, "the app's network stays with nothing on it");
        assert!(
            from_app.contains("named") && !from_app.contains("unnamed"),
            "{from_app}"
        );
        assert!(
            from_app.contains("refused"),
            "the app reaches its helper: {from_app}"
        );
        assert!(from_other.contains("unnamed"), "{from_other}");
        assert!(
            !from_other.contains("refused") && !from_other.contains("rc=0"),
            "another app reaches the helper: {from_other}"
        );
        for (from, said) in [("the helper", &helper_to_db), ("the worker", &worker_to_db)] {
            assert!(
                said.contains("db-named")
                    && said.contains("host-named")
                    && !said.contains("unnamed")
                    && said.contains("refused"),
                "{from} reaches the database by its URL's host: {said}"
            );
        }
        assert!(after_shop, "the database is still on the app's network");
        assert!(!after_db && env_after_db);
        assert_eq!(after_all, (false, false));
    }
}
