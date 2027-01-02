//! A workload as the node runs it (spec 026 / H05, plan §2 `compile`): one [`ProcessSpec`] per
//! process, on its project-environment's network, named by its definition. A helper only its app
//! reaches that answers on a port (spec 089 / H68 decision 12, [`Process::reach`]) joins its app's
//! own network alone, and the app's other processes and the resources made for it join that
//! network beside the environment's ([`app_network`]); the node connects and disconnects their
//! running containers, so a database made for the app is never replaced for it.
//!
//! What a node does not run yet is refused here, at plan time, with the reason a person reads:
//! a named volume's sub-path and the owner of a named volume or a disk tmpfs (the volume helper,
//! spec H13), a bind volume's owner (never: One does not change a host path), references to
//! another resource's output left unresolved by the release, what a node's jobs do not do yet
//! ([`job_problems`]), scaling by load (a node pool, spec H26) and Zero renders. File volumes are folded into the files of the processes
//! that mount them ([`lowered`]), which the node writes to the container's tmpfs. Secret
//! variables and files go to the node as references to their release (spec 025 / H04): the
//! node fetches the values just in time. Probes are carried by the workload and not run yet: a
//! running replica counts as ready.

use ever_one_node_proto::job::JobSpec;
use ever_one_node_proto::runtime::{MetricsEndpoint, RolloutSpec, Strategy};
use std::collections::BTreeMap;

use ever_one_deploy_api::mount_paths::{normalize_absolute, normalize_relative};
use ever_one_deploy_api::workload::{
    CertificatePart, FileMount, GpuRequest, IoLimits, Probe, ProbeKind as WorkloadProbeKind,
    Process, Protocol, RestartPolicy, RuntimeOptions, TmpfsMedium, VolumeKind, Workload,
    canonical_json, sha256,
};
use ever_one_deploy_api::workload_target::{Subject, template_hash};
use ever_one_node_proto::runtime::{
    FileCertificate, FileSpec, Gpu, LABEL_APP_NETWORK, LABEL_ENVIRONMENT, LABEL_PROJECT,
    LABEL_WORKSPACE, Limits, NetworkSpec, PortSpec, ProbeKind, ProbeSpec, ProcessSpec, Restart,
    RuntimeSpec, Scratch, SecretEnv, SecretOnNode, Tmpfs, UlimitSpec, app_network_name,
    network_name, scope_key,
};
use ever_one_node_proto::runtime::{VolumeIo, VolumeMountSpec};
use ever_one_node_proto::volume::{NodeDriver, VolumeCreate, VolumePart};

/// The scope of `subject` on its node: its environment and its resource (with the instance).
#[must_use]
pub fn scope(subject: &Subject) -> String {
    scope_key(&subject.environment, &subject.key())
}

/// The network of `subject`'s project-environment.
#[must_use]
pub fn network(subject: &Subject) -> NetworkSpec {
    NetworkSpec {
        name: network_name(&subject.project, &subject.environment),
        labels: [
            (LABEL_WORKSPACE, subject.workspace.to_string()),
            (LABEL_PROJECT, subject.project.clone()),
            (LABEL_ENVIRONMENT, subject.environment.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect(),
    }
}

/// The own network of the app `workload` belongs to, when it has one (spec 089 / H68 decision
/// 12, [`Workload::app_network`]): named by the app, so the app and the resources made for it
/// name the same network. A ref's own instance (the subject's `instance`) has one of its own,
/// `<app>_<instance>`, which the instances made for it for that ref name too: two refs on one node
/// never share one (an app's name holds no `_`, so no app's network is another's instance's).
/// Labelled with its name ([`LABEL_APP_NETWORK`]), so the node removes it once no process on it
/// joins it and nothing is on it, whichever resource's apply that is. A process that joins or
/// leaves it is connected or disconnected where it runs, with no restart: a process's definition
/// never covers it.
#[must_use]
pub fn app_network(subject: &Subject, workload: &Workload) -> Option<NetworkSpec> {
    let app = workload.app_network.as_deref()?;
    let own = match &subject.instance {
        Some(instance) => format!("{app}_{instance}"),
        None => app.to_owned(),
    };
    let mut spec = network(subject);
    spec.name = app_network_name(&subject.project, &subject.environment, &own);
    spec.labels
        .insert(LABEL_APP_NETWORK.to_owned(), spec.name.clone());
    Some(spec)
}

/// Whether `p` is a helper only its app reaches that answers on a port: on a server it joins its
/// app's own network alone (spec 089 / H68 decision 12). A helper without a port has nothing
/// anyone could reach, so it stays on its environment's network as well.
#[must_use]
pub fn private(p: &Process) -> bool {
    p.reach.is_some() && !p.ports.is_empty()
}

/// `workload` as a node runs it: each file volume folded into the files of the processes that
/// mount it (spec 034 / H13 decision 14). Each item is one file at the mount's path
/// joined with the item's, read-only, with its mode (`0o444` unless set), owner, and content or
/// secret reference. The node writes every file of a container to that container's tmpfs, so
/// nothing reaches its disk. A change of content is a change of the process, so it is replaced,
/// and a rollback brings the previous files back with the previous release.
///
/// The plan is made on this workload and so is the state sent, so the two agree; the plan still
/// names the workload it was asked for.
#[must_use]
pub fn lowered(workload: &Workload) -> Workload {
    let mut out = workload.clone();
    if !workload.volumes.iter().any(|v| v.kind == VolumeKind::File) {
        return out;
    }
    out.volumes.retain(|v| v.kind != VolumeKind::File);
    for p in &mut out.processes {
        for m in std::mem::take(&mut p.mounts) {
            let Some(volume) = workload
                .volumes
                .iter()
                .find(|v| v.name == m.volume && v.kind == VolumeKind::File)
            else {
                p.mounts.push(m);
                continue;
            };
            let base = normalize_absolute(&m.path).unwrap_or_else(|_| m.path.clone());
            let base = base.trim_end_matches('/');
            p.files.extend(volume.files.iter().map(|f| FileMount {
                mount_path: format!(
                    "{base}/{}",
                    normalize_relative(&f.path).unwrap_or_else(|_| f.path.clone())
                ),
                mode: f.mode.unwrap_or(0o444),
                uid: f.uid,
                gid: f.gid,
                content: f.content.clone(),
                secret_ref: f.secret_ref.clone(),
                certificate: None,
            }));
        }
    }
    out
}

/// What a node cannot run of `workload`, in words; empty when it can run all of it.
#[must_use]
pub fn problems(workload: &Workload) -> Vec<String> {
    let mut out: Vec<String> = workload
        .problems()
        .iter()
        .map(|p| format!("{}: {}", p.pointer, p.message))
        .collect();
    // Two files at one path of a container: a file volume's and the process's own, or two file
    // volumes mounted where their files meet.
    for p in &lowered(workload).processes {
        let mut seen = std::collections::BTreeSet::new();
        for f in &p.files {
            if !seen.insert(f.mount_path.as_str()) {
                out.push(format!(
                    "`{}`: two files are mounted at `{}`",
                    p.name, f.mount_path
                ));
            }
        }
    }
    out.extend(job_problems(workload));
    if workload.render.is_some() {
        out.push("a Zero render is not served from a server".into());
    }
    for p in &workload.processes {
        let name = &p.name;
        for m in &p.mounts {
            out.extend(mount_problem(workload, name, m));
        }
        if p.autoscale.is_some() {
            out.push(format!(
                "`{name}`: scaling by load needs a node pool (spec H26); set a replica count"
            ));
        }
        for env in &p.env {
            if env.resource_ref.is_some() {
                out.push(format!(
                    "`{name}`: `{}` is another resource's output, which its release resolves; \
                     cut a release to deploy it to a server",
                    env.name
                ));
            }
        }
    }
    out
}

/// What a node cannot do yet of `workload`'s jobs (spec 040 / H19): a job's own variable
/// from a secret or another resource (its process's come with it), and a subset of its
/// process's volumes (all of them or none). A schedule or a zone the schedule contract
/// refuses is named with its field. The `exec` mode is the adapter's to judge: it needs a node
/// that claims `jobs_exec_mode` ([`exec_jobs`]).
#[must_use]
pub fn job_problems(workload: &Workload) -> Vec<String> {
    let mut out = Vec::new();
    for job in &workload.jobs {
        let name = &job.name;
        for env in &job.env_overrides {
            if env.secret_ref.is_some() || env.resource_ref.is_some() {
                out.push(format!(
                    "job `{name}`: `{}` comes from a secret or another resource, which a job's own                      variables cannot on a server yet; set it on the process `{}`",
                    env.name, job.process
                ));
            }
        }
        if let Some(mounts) = &job.mounts {
            let all = workload
                .processes
                .iter()
                .find(|p| p.name == job.process)
                .map(|p| {
                    p.mounts
                        .iter()
                        .map(|m| m.volume.as_str())
                        .collect::<std::collections::BTreeSet<_>>()
                })
                .unwrap_or_default();
            let asked = mounts
                .iter()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>();
            if !asked.is_empty() && asked != all {
                out.push(format!(
                    "job `{name}`: a server gives a job all of its process's volumes or none;                      leave `mounts` out or list every one"
                ));
            }
        }
        if let Some(cron) = &job.schedule
            && let Err(e) = ever_one_schedule_api::Cron::parse(cron)
        {
            out.push(format!("job `{name}`: {e}"));
        }
        if let Some(zone) = &job.timezone
            && let Err(e) = ever_one_schedule_api::Zone::parse(zone)
        {
            out.push(format!("job `{name}`: {e}"));
        }
    }
    out
}

/// The names of `workload`'s jobs that run inside a replica (spec 040 decision 16).
#[must_use]
pub fn exec_jobs(workload: &Workload) -> Vec<&str> {
    use ever_one_deploy_api::workload::JobMode;
    workload
        .jobs
        .iter()
        .filter(|j| j.mode == JobMode::Exec)
        .map(|j| j.name.as_str())
        .collect()
}

/// `workload`'s scheduled jobs as the node runs them (spec 040 / H19 decision 8): each a run of
/// its process, plain variables only. A job without a schedule runs only when asked and is not
/// sent. A job with no zone is read in UTC (spec 040: One holds no workspace zone yet).
#[must_use]
pub fn jobs(subject: &Subject, workload: &Workload, release: Option<&str>) -> Vec<JobSpec> {
    use ever_one_deploy_api::workload::JobConcurrency;
    use ever_one_node_proto::job::Concurrency;
    workload
        .jobs
        .iter()
        .filter_map(|job| {
            let cron = job.schedule.clone()?;
            let mut command = match &job.shell {
                Some(shell) => shell.command(),
                None => job.command.clone(),
            };
            command.extend(job.args.iter().cloned());
            let resources = job.resources.clone().unwrap_or_default();
            Some(JobSpec {
                workspace: subject.workspace.to_string(),
                project: subject.project.clone(),
                environment: subject.environment.clone(),
                resource: subject.key(),
                name: job.name.clone(),
                process: job.process.clone(),
                release: release.unwrap_or_default().to_owned(),
                cron,
                timezone: job.timezone.clone(),
                suspended: false,
                command,
                env: job
                    .env_overrides
                    .iter()
                    .filter_map(|e| Some((e.name.clone(), e.value.clone()?)))
                    .collect(),
                volumes: job.mounts.as_ref().is_none_or(|m| !m.is_empty()),
                concurrency: match job.concurrency {
                    JobConcurrency::Forbid => Concurrency::Forbid,
                    JobConcurrency::Allow => Concurrency::Allow,
                    JobConcurrency::Replace => Concurrency::Replace,
                },
                starting_deadline_s: job.starting_deadline_s,
                active_deadline_s: job.active_deadline_s,
                retries: job.retries,
                backoff_base_s: job.backoff.base_s,
                backoff_max_s: job.backoff.max_s,
                cpu_millis: resources.cpu_millis,
                memory_mib: resources.memory_mib,
                exec: job.mode == ever_one_deploy_api::workload::JobMode::Exec,
            })
        })
        .collect()
}

/// Marks the jobs named in `suspended` suspended and the others not (spec 040 decision 24).
pub fn suspend(jobs: &mut [JobSpec], suspended: &[String]) {
    for job in jobs {
        job.suspended = suspended.contains(&job.name);
    }
}

/// What a node cannot do yet of the mount `m` of the process `name`, if anything (spec 034 /
/// H13): a named volume's sub-path and owner, and a disk tmpfs's owner, need the volume helper
/// to prepare them at the first attach; a bind volume's owner is never changed by One.
fn mount_problem(
    workload: &Workload,
    name: &str,
    m: &ever_one_deploy_api::workload::Mount,
) -> Option<String> {
    let volume = workload.volumes.iter().find(|v| v.name == m.volume)?;
    let owner = m.uid.is_some() || m.gid.is_some() || m.mode.is_some();
    match volume.kind {
        VolumeKind::Named if m.sub_path.is_some() => Some(format!(
            "`{name}`: a sub_path of a named volume on a server comes with spec H13's volume \
             helper; mount `{}` whole",
            m.volume
        )),
        VolumeKind::Named if owner => Some(format!(
            "`{name}`: the owner and mode of named volume `{}` on a server come with spec H13's \
             volume helper",
            m.volume
        )),
        VolumeKind::Bind if owner => Some(format!(
            "`{name}`: One never changes the owner or mode of a host path; set them on the \
             server for bind volume `{}`",
            m.volume
        )),
        VolumeKind::Tmpfs if owner && volume.medium.unwrap_or_default() == TmpfsMedium::Disk => {
            Some(format!(
                "`{name}`: the owner and mode of disk tmpfs `{}` on a server come with spec \
                 H13's volume helper; a tmpfs in memory takes them now",
                m.volume
            ))
        }
        _ => None,
    }
}

/// Whether `workload` mounts a host path (a bind volume, decision 12).
#[must_use]
pub fn binds(workload: &Workload) -> bool {
    workload.volumes.iter().any(|v| v.kind == VolumeKind::Bind)
}

/// `p`'s files as the node writes them: plain content, a secret as a reference to the release
/// (`reference`, by the file's path), or a part of a certificate the edge state carries (spec
/// H06 decision 10c).
fn files(p: &Process, reference: &dyn Fn(&str) -> SecretOnNode) -> Vec<FileSpec> {
    p.files
        .iter()
        .map(|f| FileSpec {
            path: f.mount_path.clone(),
            mode: f.mode,
            uid: f.uid,
            gid: f.gid,
            content: f.content.clone(),
            secret: f.secret_ref.as_ref().map(|_| reference(&f.mount_path)),
            certificate: f.certificate.as_ref().map(|c| FileCertificate {
                host: c.host.clone(),
                key: c.part == CertificatePart::Key,
                signal: c.on_renew.as_ref().and_then(|o| o.signal.clone()),
            }),
        })
        .collect()
}

/// Whether the process `name` of `workload` mounts a file volume.
#[must_use]
pub fn mounts_files(workload: &Workload, name: &str) -> bool {
    workload
        .processes
        .iter()
        .filter(|p| p.name == name)
        .flat_map(|p| &p.mounts)
        .any(|m| {
            workload
                .volumes
                .iter()
                .any(|v| v.name == m.volume && v.kind == VolumeKind::File)
        })
}

/// What a node holds volumes with (spec 034 / H13), from its capabilities: whether its
/// agent runs the `image` driver and encrypts, and whether it is a platform target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodeVolumes {
    /// It holds `image` volumes.
    pub image: bool,
    /// It encrypts them.
    pub encryption: bool,
    /// It is a platform target (no workspace's own server).
    pub platform: bool,
}

impl NodeVolumes {
    /// What a node with `caps` holds; `platform` when it is no workspace's own server.
    #[must_use]
    pub fn of(caps: &ever_one_deploy_api::workload_target::Capabilities, platform: bool) -> Self {
        let image = caps.volume_drivers.iter().any(|d| d == "image");
        Self {
            image,
            encryption: image && caps.volume_encryption,
            platform,
        }
    }

    /// Decision 6's driver for `v`, and whether it is encrypted. `image` for an encrypted volume
    /// (decision 19; only a `volume` resource's, whose key One keeps), for one with IO
    /// limits (decision 11: they throttle an `image` volume's device), and for every volume on a
    /// platform target; `dir` otherwise, and wherever the agent does not run the helper.
    #[must_use]
    pub fn choose(self, v: &ever_one_deploy_api::workload::WorkloadVolume) -> (NodeDriver, bool) {
        if !self.image {
            return (NodeDriver::Dir, false);
        }
        let encrypted = self.encryption && v.encryption.is_some() && v.volume_id.is_some();
        if encrypted || v.io_limits.is_some() || self.platform {
            (NodeDriver::Image, encrypted)
        } else {
            (NodeDriver::Dir, false)
        }
    }
}

/// An inline named volume that requires encryption: refused, since its key would have no `volume`
/// resource to belong to, and a volume is never silently unencrypted.
#[must_use]
pub fn encryption_problems(workload: &Workload) -> Vec<String> {
    workload
        .volumes
        .iter()
        .filter(|v| {
            v.kind == VolumeKind::Named
                && v.volume_id.is_none()
                && v.encryption == Some(ever_one_deploy_api::workload::Encryption::Required)
        })
        .map(|v| {
            format!(
                "the volume `{}` requires encryption: make it a `volume` resource, whose key One \
                 keeps",
                v.name
            )
        })
        .collect()
}

/// The named volumes of `workload` as the node holds them (spec 034 / H13): `ever-<volume id>`
/// (or `ever-<resource>-<name>` for an app's inline volume), with the driver and encryption
/// `holds` chooses (decision 6), the default pool unless the volume names its class, and
/// what the workload calls it with its hash, which `observe` echoes back.
#[must_use]
pub fn volumes(subject: &Subject, workload: &Workload, holds: NodeVolumes) -> Vec<VolumeCreate> {
    workload
        .volumes
        .iter()
        .filter_map(|v| {
            let name = v.data_name(&subject.resource)?;
            let (driver, encrypted) = holds.choose(v);
            Some(VolumeCreate {
                id: name.trim_start_matches("ever-").to_owned(),
                name,
                driver,
                pool: v.class.clone(),
                size_mib: v.size_mib.unwrap_or(1024),
                part: Some(VolumePart {
                    name: v.name.clone(),
                    hash: part_hash(v),
                }),
                encrypted,
            })
        })
        .collect()
}

/// `runtime` with `process`'s tmpfs volumes added (spec 034 / H13 decision 13): in memory as the
/// engine's tmpfs mounts with the mount's owner and mode, on disk as scratch removed with the
/// container; unchanged, and absent when absent, without any.
fn with_tmpfs(
    runtime: Option<RuntimeSpec>,
    workload: &Workload,
    process: &Process,
) -> Option<RuntimeSpec> {
    let mut tmpfs = Vec::new();
    let mut scratch = Vec::new();
    for m in &process.mounts {
        let Some(volume) = workload
            .volumes
            .iter()
            .find(|v| v.name == m.volume && v.kind == VolumeKind::Tmpfs)
        else {
            continue;
        };
        if volume.medium.unwrap_or_default() == TmpfsMedium::Disk {
            scratch.push(Scratch {
                path: m.path.clone(),
                size_mib: volume.tmpfs_size_mib(),
            });
        } else {
            tmpfs.push(Tmpfs {
                path: m.path.clone(),
                size_mib: volume.tmpfs_size_mib(),
                uid: m.uid,
                gid: m.gid,
                mode: m.mode,
            });
        }
    }
    if tmpfs.is_empty() && scratch.is_empty() {
        return runtime;
    }
    let mut runtime = runtime.unwrap_or_default();
    runtime.tmpfs.extend(tmpfs);
    runtime.scratch.extend(scratch);
    Some(runtime)
}

/// The workload's volumes the node holds nothing for (a tmpfs lives inside its containers, a
/// bind volume is the host's, a file volume's files are its processes'), as `observe` echoes them.
#[must_use]
pub fn inline_volumes(workload: &Workload) -> Vec<VolumePart> {
    workload
        .volumes
        .iter()
        .filter(|v| {
            matches!(
                v.kind,
                VolumeKind::Tmpfs | VolumeKind::Bind | VolumeKind::File
            )
        })
        .map(|v| VolumePart {
            name: v.name.clone(),
            hash: part_hash(v),
        })
        .collect()
}

/// The hash of a workload volume's definition: the plan's (`sha256` of its canonical JSON).
fn part_hash(v: &ever_one_deploy_api::workload::WorkloadVolume) -> String {
    sha256(&canonical_json(
        &serde_json::to_value(v).unwrap_or(serde_json::Value::Null),
    ))
}

/// `process`'s mounts of the workload's named volumes, by their names on the node, and of its
/// bind volumes, by their host paths (which the node checks again).
fn mounts(subject: &Subject, workload: &Workload, process: &Process) -> Vec<VolumeMountSpec> {
    process
        .mounts
        .iter()
        .filter_map(|m| {
            let volume = workload.volumes.iter().find(|v| v.name == m.volume)?;
            if volume.kind == VolumeKind::Bind {
                return Some(VolumeMountSpec {
                    name: volume.name.clone(),
                    path: m.path.clone(),
                    read_only: m.read_only || volume.read_only,
                    host_path: volume.host_path.clone(),
                    sub_path: m.sub_path.clone(),
                    // A host path is not a device of its own: nothing to throttle.
                    io: None,
                });
            }
            Some(VolumeMountSpec {
                name: volume.data_name(&subject.resource)?,
                path: m.path.clone(),
                read_only: m.read_only,
                io: volume.io_limits.filter(IoLimits::any).map(|l| VolumeIo {
                    read_mbps: l.read_mbps,
                    write_mbps: l.write_mbps,
                    read_iops: l.read_iops,
                    write_iops: l.write_iops,
                }),
                ..VolumeMountSpec::default()
            })
        })
        .collect()
}

/// A workload probe as the node runs it: its port by number.
fn probe(process: &Process, probe: &Probe) -> ProbeSpec {
    ProbeSpec {
        kind: match probe.kind {
            WorkloadProbeKind::Http => ProbeKind::Http,
            WorkloadProbeKind::Tcp => ProbeKind::Tcp,
            WorkloadProbeKind::Exec => ProbeKind::Exec,
        },
        port: probe.port.as_deref().and_then(|name| {
            process
                .ports
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.port)
        }),
        path: probe.path.clone(),
        command: probe.command.clone(),
        period_s: probe.period_seconds,
        timeout_s: probe.timeout_seconds,
        failure_threshold: probe.failure_threshold,
    }
}

/// The typed runtime options as the node passes them to the engine (checked by
/// `Workload::problems` and, for privilege, by placement).
fn runtime(options: &RuntimeOptions) -> RuntimeSpec {
    RuntimeSpec {
        cap_add: options.cap_add.clone(),
        sysctls: options.sysctls.clone(),
        devices: options.devices.clone(),
        shm_mib: options.shm_mib,
        tmpfs: options
            .tmpfs
            .iter()
            .map(|t| Tmpfs {
                path: t.path.clone(),
                size_mib: t.size_mib,
                ..Tmpfs::default()
            })
            .collect(),
        scratch: Vec::new(),
        init: options.init,
        stop_signal: options.stop_signal.clone(),
        hostname: options.hostname.clone(),
        extra_hosts: options.extra_hosts.clone(),
        ulimits: options
            .ulimits
            .iter()
            .map(|(name, l)| {
                (
                    name.clone(),
                    UlimitSpec {
                        soft: l.soft,
                        hard: l.hard,
                    },
                )
            })
            .collect(),
        read_only_root: options.read_only_root,
        privileged: options.privileged,
    }
}

const fn gpu(request: GpuRequest) -> Gpu {
    match request {
        GpuRequest::All(_) => Gpu::All,
        GpuRequest::Count(n) => Gpu::Count(n),
    }
}

const fn restart(policy: RestartPolicy) -> Restart {
    match policy {
        RestartPolicy::Always => Restart::Always,
        RestartPolicy::OnFailure => Restart::OnFailure,
        RestartPolicy::Never => Restart::Never,
    }
}

/// `workload`'s processes as the node runs them, outside a release (no secrets).
///
/// # Errors
/// What the node cannot run ([`problems`]), joined.
pub fn compile(subject: &Subject, workload: &Workload) -> Result<Vec<ProcessSpec>, String> {
    compile_for(subject, workload, None)
}

/// Whether `workload` names a secret (a variable or a file).
fn has_secrets(workload: &Workload) -> bool {
    workload.processes.iter().any(|p| {
        p.env.iter().any(|e| e.secret_ref.is_some())
            || p.files.iter().any(|f| f.secret_ref.is_some())
    })
}

/// The more names `p` answers by on its app's own network `app` (spec 089 / H68 decision 12): the
/// process that answers for the resource ([`hosts`]) answers there by the same host, the URL's
/// host of a database made for the app (`app_host`) or the app's own `internal_host`, which its
/// helpers on that network alone are given too (`EVER_ONE_INTERNAL_HOST`). No other process does,
/// not even another with a port.
fn app_aliases(
    subject: &Subject,
    app: Option<&str>,
    workload: &Workload,
    p: &Process,
) -> Vec<String> {
    if app.is_none() || hosts(subject, workload, p).is_empty() {
        return Vec::new();
    }
    workload
        .app_host
        .clone()
        .or_else(|| workload.internal_host.as_ref().map(|h| h.host.clone()))
        .into_iter()
        .collect()
}

/// The more names `p` is reached by on its home network: the resource's host for the process that
/// answers for it ([`hosts`]), and for a helper on its app's network alone a host of its own,
/// `<process>.<the app's internal_host>` (spec 089 / H68 decision 12). The app's other processes
/// are on the environment's network too, where a process of another app may have the helper's bare
/// name, so the bare name does not say whose it is; this host does. A ref's own instance gives its
/// helpers the same one: no other instance is on its network.
fn home_names(
    subject: &Subject,
    app: Option<&str>,
    workload: &Workload,
    p: &Process,
) -> Vec<String> {
    match &workload.internal_host {
        Some(h) if app.is_some() && private(p) => vec![format!("{}.{}", p.name, h.host)],
        _ => hosts(subject, workload, p),
    }
}

/// The more names `p` answers by on its environment's network (spec 026 / H05 decision 5): the
/// host the resource's outputs name, when `p` is the process that answers there. A ref's own
/// instance of the resource does not: the environment's instance answers there. A helper only
/// its app reaches never does: it is not on that network ([`private`]).
fn hosts(subject: &Subject, workload: &Workload, p: &Process) -> Vec<String> {
    match &workload.internal_host {
        Some(h)
            if h.process == p.name
                && !p.ports.is_empty()
                && !private(p)
                && subject.instance.is_none() =>
        {
            vec![h.host.clone()]
        }
        _ => Vec::new(),
    }
}

/// `p`'s ports as the node publishes them.
fn port_specs(p: &Process) -> Vec<PortSpec> {
    p.ports
        .iter()
        .map(|port| PortSpec {
            name: port.name.clone(),
            port: port.port,
            protocol: match port.protocol {
                Protocol::Tcp => "tcp",
                Protocol::Udp => "udp",
            }
            .to_owned(),
        })
        .collect()
}

/// `workload`'s processes as the node runs them, for `release`: each secret variable and secret
/// file is a reference to it, which the node resolves just in time (spec 025 / H04).
///
/// # Errors
/// What the node cannot run ([`problems`]), joined; secrets without a release.
pub fn compile_for(
    subject: &Subject,
    workload: &Workload,
    release: Option<&str>,
) -> Result<Vec<ProcessSpec>, String> {
    let problems = problems(workload);
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    // The node runs the processes with their file volumes' files; they report the hash of
    // the process as the workload has it, and their definition covers the files.
    let hashes = workload.process_hashes();
    let workload = &lowered(workload);
    if release.is_none() && has_secrets(workload) {
        return Err(
            "a server fetches secrets for the release it runs: roll a release out to deploy them"
                .into(),
        );
    }
    let release = release.unwrap_or_default();
    let reference = |secret: &str| SecretOnNode {
        secret: secret.to_owned(),
        release: release.to_owned(),
    };
    let network = network(subject).name;
    // Spec 089 / H68 decision 12: the app's processes join its network beside the
    // environment's, and a helper joins it alone (`app_only`: an agent that predates it keeps
    // the helper on the environment's network, as before).
    let app = app_network(subject, workload).map(|n| n.name);
    Ok(workload
        .processes
        .iter()
        .map(|p| ProcessSpec {
            volumes: mounts(subject, workload, p),
            // Spec 037 / H16 decision 16: the agent reads the process's own metrics.
            metrics: p.metrics.as_ref().map(|m| MetricsEndpoint {
                port: m.port,
                path: m.path.clone(),
            }),
            workspace: subject.workspace.to_string(),
            project: subject.project.clone(),
            environment: subject.environment.clone(),
            resource: subject.key(),
            process: p.name.clone(),
            release: String::new(),
            template: Some(template_hash(p)),
            spec_hash: hashes.get(&p.name).cloned(),
            image: p.image.reference(),
            command: p.command.clone(),
            args: p.args.clone(),
            env: p
                .env
                .iter()
                .filter_map(|e| Some((e.name.clone(), e.value.clone()?)))
                .collect::<BTreeMap<_, _>>(),
            secret_env: p
                .env
                .iter()
                .filter(|e| e.secret_ref.is_some())
                .map(|e| SecretEnv {
                    name: e.name.clone(),
                    value_from: reference(&e.name),
                })
                .collect(),
            files: files(p, &reference),
            ports: port_specs(p),
            limits: Limits {
                cpu_millis: p.resources.cpu_millis,
                memory_mib: p.resources.memory_mib,
                pids: None,
                gpu: p.resources.gpu.map(gpu),
            },
            restart: restart(p.restart),
            user: p.user.clone(),
            replicas: p.replicas,
            network: network.clone(),
            extra_networks: app.iter().cloned().collect(),
            app_aliases: app_aliases(subject, app.as_deref(), workload, p),
            app_only: app.is_some() && private(p),
            aliases: home_names(subject, app.as_deref(), workload, p),
            // A startup probe gates the others in the spec; until the supervisor knows it, the
            // readiness probe alone decides when a replica serves.
            readiness: p.probes.readiness.as_ref().map(|r| probe(p, r)),
            liveness: p.probes.liveness.as_ref().map(|l| probe(p, l)),
            runtime: with_tmpfs(p.runtime.as_ref().map(runtime), workload, p),
            // The resource's rollout policy is set by the adapter (it lives in the resource's
            // deploy block, not in the workload).
            // Decision 14: a singleton is replaced stop-first (the adapter keeps the resource's
            // timeout).
            rollout: p.singleton.then(|| RolloutSpec {
                strategy: Strategy::Recreate,
                ..RolloutSpec::default()
            }),
            stop_grace_s: Some(p.termination_grace_seconds),
            depends_on: p
                .depends_on
                .iter()
                .map(|d| ever_one_node_proto::runtime::StartAfter {
                    process: d.process.clone(),
                    healthy: d.condition == ever_one_deploy_api::workload::StartCondition::Healthy,
                })
                .collect(),
        })
        .collect())
}
