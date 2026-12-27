//! The machine driver of machines v0 (spec 015 decisions 18–22): the backend steps of
//! `machine.provision` (PS §7.3 P3–P5), `:start`, `:stop` and `:destroy`, run in the provisioner's
//! process after the API committed the job. Each step is recorded in `machine_jobs.steps` and
//! `provider_ops`; no transaction is held across a backend call (the handover's rule). **The
//! enrollment token lives only in memory**: it is handed to the provision task and dropped once
//! `create()` has rendered it; a process that dies before that fails the job `enrollment_token_lost`
//! on the next boot.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ever_one_platform_api::provisioner::{MachineSpec, MachineState, Mode};
use ever_one_provisioner_api::labels::{
    MachineLabels, hostname, key, label_value, short10, volume_name,
};
use ever_one_provisioner_api::{
    CreateMachine, DataVolume, DestroyReason, DestroyRequest, DestroyTarget, EgressAllowlist,
    IdempotencyKey, ImageFormat, ImageSelector, Isolation, LabelSelector, MachineRef, OpOutcome,
    Placement, ProviderKind, ProviderResource, ProvisionError, Provisioner, SecretString,
    SizeClass, StopMode, VerifiedExport, VolumeRef, cloudinit,
};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::Service;
use crate::mstore::{self, DestroyAudit, Learned, MachineRow};

/// What a job does.
pub(crate) enum Work {
    /// `machine.provision` for a new machine (the spec carries the write-only token).
    Provision {
        pjob: String,
        machine_id: String,
        spec: Box<MachineSpec>,
    },
    /// Resume a provision job whose `create` step finished (boot recovery).
    AwaitRunning { pjob: String, machine_id: String },
    /// A provision job that died before `create` finished: the token is gone.
    TokenLost { pjob: String, machine_id: String },
    /// `:start` / `:stop`.
    Power {
        pjob: String,
        machine_id: String,
        start: bool,
        force: bool,
        timeout: Duration,
    },
    /// `:hibernate` (the export gate already passed; spec 018 decision 8).
    Hibernate {
        pjob: String,
        machine_id: String,
        export: Option<VerifiedExport>,
        subject: Option<String>,
    },
    /// `:destroy` (preconditions and the export gate already passed).
    Destroy {
        pjob: String,
        machine_id: String,
        reason: DestroyReason,
        mode: String,
        approvals: Vec<String>,
        export: Option<VerifiedExport>,
        subject: Option<String>,
    },
}

impl std::fmt::Debug for Work {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, pjob) = match self {
            Self::Provision { pjob, .. } => ("provision", pjob),
            Self::AwaitRunning { pjob, .. } => ("await_running", pjob),
            Self::TokenLost { pjob, .. } => ("token_lost", pjob),
            Self::Power { pjob, .. } => ("power", pjob),
            Self::Hibernate { pjob, .. } => ("hibernate", pjob),
            Self::Destroy { pjob, .. } => ("destroy", pjob),
        };
        f.debug_struct("Work")
            .field("kind", &kind)
            .field("pjob", pjob)
            .finish_non_exhaustive()
    }
}

impl Work {
    /// The job this work belongs to.
    pub(crate) fn pjob(&self) -> &str {
        match self {
            Self::Provision { pjob, .. }
            | Self::AwaitRunning { pjob, .. }
            | Self::TokenLost { pjob, .. }
            | Self::Power { pjob, .. }
            | Self::Hibernate { pjob, .. }
            | Self::Destroy { pjob, .. } => pjob,
        }
    }
}

/// How often a running job renews its lease (2 minutes): a job whose process lives is never taken
/// for an orphan, however long a backend step waits.
const HEARTBEAT: Duration = Duration::from_secs(30);

/// Starts the work on its own task.
pub(crate) fn spawn(svc: &Arc<Service>, work: Work) {
    let svc = svc.clone();
    tokio::spawn(async move { run(&svc, work).await });
}

/// A failed step: where and why (the PS §3.4 code travels in `machine.failed`).
struct Failure {
    step: &'static str,
    code: String,
    message: String,
    created: bool,
}

fn failure(step: &'static str, e: &ProvisionError, created: bool) -> Failure {
    Failure {
        step,
        code: e.http().code.to_owned(),
        message: e.to_string(),
        created,
    }
}

pub(crate) const fn kind_of(backend: &str) -> ProviderKind {
    match backend.as_bytes() {
        b"proxmox" => ProviderKind::Proxmox,
        b"k8s" => ProviderKind::Kubernetes,
        _ => ProviderKind::Hetzner,
    }
}

fn format_of(backend: &str) -> ImageFormat {
    match backend {
        "proxmox" => ImageFormat::ProxmoxTemplate,
        "k8s" => ImageFormat::Oci,
        _ => ImageFormat::HetznerSnapshot,
    }
}

pub(crate) fn size_of(class: &str) -> SizeClass {
    match class {
        "small" => SizeClass::Small,
        "heavy" => SizeClass::Heavy,
        "xheavy" => SizeClass::XHeavy,
        _ => SizeClass::Standard,
    }
}

/// A step key (`<pjob>.<step>`, PS §3.3).
fn idem(key: &str) -> IdempotencyKey {
    IdempotencyKey::or_digest(key)
}

fn mref(m: &MachineRow) -> MachineRef {
    MachineRef {
        provider: kind_of(&m.backend),
        provider_id: m.provider_server_id.clone().unwrap_or_default(),
        machine_id: m.machine_id.clone(),
    }
}

impl Service {
    /// A connection for the driver. A busy pool (`PoolTimedOut`) is waited out a few times rather
    /// than dropping the step it was for (a state transition lost to a moment of contention leaves
    /// a machine stuck until recovery).
    async fn conn(&self) -> Option<sqlx::pool::PoolConnection<sqlx::Postgres>> {
        let mut pause = Duration::from_secs(1);
        for attempt in 1..=5 {
            match self.pool.acquire().await {
                Ok(c) => return Some(c),
                Err(sqlx::Error::PoolTimedOut) if attempt < 5 => {
                    tracing::warn!(attempt, "provisioner: the driver's database pool is busy");
                    tokio::time::sleep(pause).await;
                    pause *= 2;
                }
                Err(error) => {
                    tracing::error!(%error, "provisioner: driver database");
                    return None;
                }
            }
        }
        None
    }

    async fn record(&self, pjob: &str, step: &str, state: &str, error: Option<&str>) {
        if let Some(mut c) = self.conn().await
            && let Err(error) = mstore::step(&mut c, pjob, step, state, error).await
        {
            tracing::error!(%error, pjob, step, "provisioner: recording a step");
        }
    }

    async fn load(&self, machine_id: &str) -> Option<MachineRow> {
        let mut c = self.conn().await?;
        mstore::machine_any(&mut c, machine_id).await.ok().flatten()
    }

    async fn transition(
        &self,
        m: &MachineRow,
        state: MachineState,
        event: Option<(&str, serde_json::Value)>,
        pjob: &str,
    ) {
        let Some(mut c) = self.conn().await else {
            return;
        };
        if let Err(error) = mstore::set_state(&mut c, &m.machine_id, state).await {
            tracing::error!(%error, machine = %m.machine_id, "provisioner: machine state");
        }
        if let Some((kind, data)) = event
            && let Err(error) = mstore::event(&mut c, kind, m, Some(pjob), data).await
        {
            tracing::error!(%error, kind, "provisioner: event");
        }
    }

    async fn finish(&self, pjob: &str, state: &str, error: Option<&str>) {
        if let Some(mut c) = self.conn().await
            && let Err(e) = mstore::finish_job(&mut c, pjob, state, error).await
        {
            tracing::error!(error = %e, pjob, "provisioner: finishing a job");
        }
    }
}

async fn run(svc: &Arc<Service>, work: Work) {
    let pjob = work.pjob().to_owned();
    let beat = {
        let svc = svc.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                if let Some(mut c) = svc.conn().await
                    && let Err(error) = mstore::renew_lease(&mut c, &pjob).await
                {
                    tracing::warn!(%error, pjob, "provisioner: renewing a job lease");
                }
            }
        })
    };
    run_work(svc, work).await;
    beat.abort();
}

async fn run_work(svc: &Arc<Service>, work: Work) {
    match work {
        Work::Provision {
            pjob,
            machine_id,
            spec,
        } => provision(svc, &pjob, &machine_id, *spec).await,
        Work::AwaitRunning { pjob, machine_id } => {
            let Some(m) = svc.load(&machine_id).await else {
                return;
            };
            let outcome = match svc.backend_for(&m.target_id) {
                Ok(backend) => await_running(svc, &pjob, &m, backend.as_ref()).await,
                Err(e) => Err(failure("await_running", &e, true)),
            };
            conclude(svc, &pjob, &m, outcome).await;
        }
        Work::TokenLost { pjob, machine_id } => {
            let Some(m) = svc.load(&machine_id).await else {
                return;
            };
            // A crash between the backend's `create` and the database (PS §3.3, AT-14): a server
            // that exists already carries the token in its user-data, so it is adopted.
            if let Ok(backend) = svc.backend_for(&m.target_id)
                && let Some(adopted) = adopt(svc, &m, backend.as_ref()).await
            {
                tracing::info!(machine = %m.machine_id, server = %adopted, "provisioner: recovery adopted a created server");
                svc.record(&pjob, "create_machine", "done", Some("adopted on recovery"))
                    .await;
                let m = svc.load(&m.machine_id).await.unwrap_or(m);
                let outcome = await_running(svc, &pjob, &m, backend.as_ref()).await;
                conclude(svc, &pjob, &m, outcome).await;
                return;
            }
            let f = Failure {
                step: "create_machine",
                code: "enrollment_token_lost".into(),
                message: "the provisioner restarted before the backend created the machine; the enrollment token is never stored, so the caller retries with a fresh one".into(),
                created: true,
            };
            conclude(svc, &pjob, &m, Err(f)).await;
        }
        Work::Power {
            pjob,
            machine_id,
            start,
            force,
            timeout,
        } => power(svc, &pjob, &machine_id, start, force, timeout).await,
        Work::Hibernate {
            pjob,
            machine_id,
            export,
            subject,
        } => hibernate(svc, &pjob, &machine_id, export, subject).await,
        Work::Destroy {
            pjob,
            machine_id,
            reason,
            mode,
            approvals,
            export,
            subject,
        } => {
            destroy(
                svc,
                &pjob,
                &machine_id,
                reason,
                &mode,
                approvals,
                export,
                subject,
            )
            .await;
        }
    }
}

/// PS §7.3 P3–P5 on the backend (P1 ran in the API's transaction).
async fn provision(svc: &Arc<Service>, pjob: &str, machine_id: &str, spec: MachineSpec) {
    let Some(m) = svc.load(machine_id).await else {
        return;
    };
    let permit = svc.slot(&m.caller, &m.tenant_id).await;
    let outcome = provision_steps(svc, pjob, &m, spec).await;
    drop(permit);
    conclude(svc, pjob, &m, outcome).await;
}

#[allow(
    clippy::too_many_lines,
    reason = "PS §7.3 P3–P5, one step after another"
)]
async fn provision_steps(
    svc: &Arc<Service>,
    pjob: &str,
    m: &MachineRow,
    spec: MachineSpec,
) -> Result<(), Failure> {
    let backend = svc
        .backend_for(&m.target_id)
        .map_err(|e| failure("resolve_target", &e, false))?;
    let target = svc.target(&m.target_id).ok_or_else(|| {
        failure(
            "resolve_target",
            &ProvisionError::NotFound(m.target_id.clone()),
            false,
        )
    })?;
    // resolve_image (PS §7.3 P1's image step, per target format)
    let selector = ImageSelector {
        family: "ever-agent-base".into(),
        version: spec.image.version.clone(),
        channel: m.image_channel.clone(),
        format: format_of(&m.backend),
    };
    let image = backend
        .resolve_image(&selector)
        .await
        .map_err(|e| failure("resolve_image", &e, false))?;
    svc.record(pjob, "resolve_image", "done", None).await;
    if let Some(mut c) = svc.conn().await {
        let _ = mstore::learn(
            &mut c,
            &m.machine_id,
            &Learned {
                image_version: Some(image.version.clone()),
                ..Learned::default()
            },
        )
        .await;
    }
    // P4 create_machine with the PS §5.1 document; the token is rendered here and dropped after.
    let labels_in = MachineLabels {
        caller: m.caller.clone(),
        env: svc.settings.env.clone(),
        instance_id: m.instance_id.clone(),
        machine_id: m.machine_id.clone(),
        target_id: m.target_id.clone(),
        tenant_id: m.tenant_id.clone(),
        client_id: m.client_id.clone(),
        mode: m.mode.as_str().to_owned(),
        managed: m.managed,
        isolation: m.isolation.as_str().to_owned(),
        image_version: Some(image.version.clone()),
        caller_labels: m.labels.clone(),
    };
    let token = SecretString::new(spec.enrollment.token.clone());
    drop(spec.enrollment);
    let platform_url = svc.runtime_api_url(&m.caller);
    let enroll = cloudinit::enroll_toml(&platform_url, &m.instance_id, &token, m.mode.as_str())
        .map_err(|e| failure("create_machine", &e, false))?;
    drop(token);
    let host = hostname(&m.instance_id);
    let user_data =
        cloudinit::user_data(&host, &enroll).map_err(|e| failure("create_machine", &e, false))?;
    let egress = spec.egress_allow.as_ref().map_or_else(
        || EgressAllowlist {
            version: 0,
            hosts: Vec::new(),
            ports: vec![443, 80],
            signature: Vec::new(),
        },
        |e| EgressAllowlist {
            version: e.version,
            hosts: e.hosts.clone(),
            ports: vec![443, 80],
            signature: e.signature.clone().into_bytes(),
        },
    );
    let req = CreateMachine {
        machine_id: m.machine_id.clone(),
        instance_id: m.instance_id.clone(),
        hostname: host,
        size: size_of(&m.size_class).default_size(),
        image,
        placement: Placement {
            target: m.target_id.clone(),
            region: target.regions.first().cloned().unwrap_or_default(),
            // A resume goes where its kept volume is.
            locations: if m.predecessor_machine_id.is_some() {
                m.location.iter().cloned().collect()
            } else {
                target.locations.clone()
            },
            spread_group: Some(format!(
                "pg-{}-{}",
                short10(&m.tenant_id),
                short10(m.client_id.as_deref().unwrap_or("none"))
            )),
        },
        isolation: if m.isolation == ever_one_platform_api::provisioner::Isolation::Sandbox {
            Isolation::Sandbox
        } else {
            Isolation::Vm
        },
        egress,
        user_data,
        enroll_toml: enroll,
        labels: labels_in.labels("agent-instance", None),
        // A resume re-attaches the hibernated machine's volume instead of creating one.
        data_volume: m.volume_provider_id.is_none().then(|| DataVolume {
            name: volume_name(&m.instance_id),
            size_gb: m.disk_gb,
            labels: labels_in.labels("agent-volume", None),
        }),
        volumes: m
            .volume_provider_id
            .iter()
            .map(|id| VolumeRef {
                provider_id: id.clone(),
                name: volume_name(&m.instance_id),
            })
            .collect(),
        start: true,
    };
    if aborted(svc, m).await {
        return Err(batch_failure(false));
    }
    let step_key = format!("{pjob}.create_machine");
    let hash = hex(&Sha256::digest(
        format!(
            "{}|{}|{}",
            m.machine_id, m.target_id, req.image.provider_image
        )
        .as_bytes(),
    ));
    if let Some(mut c) = svc.conn().await {
        match mstore::op_begin(
            &mut c,
            &step_key,
            pjob,
            "create_machine",
            &m.backend,
            &m.target_id,
            &hash,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                return Err(failure(
                    "create_machine",
                    &ProvisionError::IdempotencyMismatch(step_key),
                    false,
                ));
            }
            Err(error) => tracing::error!(%error, "provisioner: provider_ops"),
        }
    }
    let created = backend.create(req, idem(&step_key)).await;
    let machine = match created {
        Ok(machine) => machine,
        Err(e) => {
            if let Some(mut c) = svc.conn().await {
                let _ = mstore::op_end(&mut c, &step_key, "failed", None).await;
            }
            // The backend may have created part of it (a volume): compensation looks by label.
            return Err(failure("create_machine", &e, true));
        }
    };
    if let Some(mut c) = svc.conn().await {
        let _ = mstore::op_end(&mut c, &step_key, "done", Some(&machine.r#ref.provider_id)).await;
        let _ = mstore::learn(
            &mut c,
            &m.machine_id,
            &Learned {
                volume_provider_id: machine
                    .status
                    .volumes
                    .first()
                    .map(|v| v.provider_id.clone()),
                provider_server_id: Some(machine.r#ref.provider_id.clone()),
                location: Some(machine.status.location.clone()).filter(|l| !l.is_empty()),
                size_name: Some(machine.status.size_name.clone()).filter(|s| !s.is_empty()),
                ipv4: machine.ipv4.map(|ip| ip.to_string()),
                image_version: None,
            },
        )
        .await;
    }
    svc.record(pjob, "create_machine", "done", None).await;
    let m = svc.load(&m.machine_id).await.unwrap_or_else(|| m.clone());
    await_running(svc, pjob, &m, backend.as_ref()).await
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            s.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
            s.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
            s
        })
}

/// P5: wait until the backend reports `Running`, then `machine.running`.
async fn await_running(
    svc: &Arc<Service>,
    pjob: &str,
    m: &MachineRow,
    backend: &dyn Provisioner,
) -> Result<(), Failure> {
    let deadline = tokio::time::Instant::now() + svc.settings.driver.running_timeout();
    loop {
        match backend.status(&mref(m)).await {
            Ok(s) if s.state == ever_one_provisioner_api::MachineState::Running => break,
            Ok(s) if s.state == ever_one_provisioner_api::MachineState::Missing => {
                return Err(failure(
                    "await_running",
                    &ProvisionError::NotFound(format!("{} vanished", m.machine_id)),
                    true,
                ));
            }
            Err(e) if !e.retryable() => return Err(failure("await_running", &e, true)),
            Ok(_) | Err(_) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(failure(
                "await_running",
                &ProvisionError::Timeout("the machine to run".into()),
                true,
            ));
        }
        tokio::time::sleep(svc.settings.driver.poll()).await;
    }
    let m = svc.load(&m.machine_id).await.unwrap_or_else(|| m.clone());
    let running = (
        "machine.running",
        json!({ "provider_server_id": m.provider_server_id, "ipv4": m.ipv4 }),
    );
    if let Some(batch) = &m.batch_id {
        // Atomic with an `all_or_nothing` abort (the batch row's lock), and the job ends with it:
        // an abort leaves a member that still has a running job to that job (`abort_batch`).
        let Some(mut c) = svc.conn().await else {
            return Err(failure(
                "await_running",
                &ProvisionError::ProviderUnavailable("the database".into()),
                true,
            ));
        };
        return match mstore::run_member(&mut c, &m, batch, pjob, running.1).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(batch_failure(true)),
            Err(error) => Err(failure(
                "await_running",
                &ProvisionError::ProviderUnavailable(error.to_string()),
                true,
            )),
        };
    }
    svc.record(pjob, "await_running", "done", None).await;
    svc.transition(&m, MachineState::Running, Some(running), pjob)
        .await;
    if let Some(predecessor) = &m.predecessor_machine_id
        && let Some(mut c) = svc.conn().await
        && let Err(error) = mstore::event(
            &mut c,
            "machine.resumed",
            &m,
            Some(pjob),
            json!({ "predecessor_machine_id": predecessor, "volume_id": m.volume_provider_id }),
        )
        .await
    {
        tracing::error!(%error, "provisioner: machine.resumed");
    }
    Ok(())
}

/// The server a crashed `create` left behind, adopted into the row (decision 13).
async fn adopt(svc: &Arc<Service>, m: &MachineRow, backend: &dyn Provisioner) -> Option<String> {
    let found = backend.find_by_labels(&machine_selector(m)).await.ok()?;
    let wanted = machine_label(m);
    let server = found.iter().find(|r| {
        matches!(r.kind.as_str(), "server" | "vm") && r.labels.get(&key("machine")) == Some(&wanted)
    })?;
    let volume = found
        .iter()
        .find(|r| r.kind == "volume" && r.labels.get(&key("machine")) == Some(&wanted))
        .map(|r| r.provider_id.clone());
    let status = backend
        .status(&MachineRef {
            provider: kind_of(&m.backend),
            provider_id: server.provider_id.clone(),
            machine_id: m.machine_id.clone(),
        })
        .await
        .ok();
    let mut c = svc.conn().await?;
    mstore::learn(
        &mut c,
        &m.machine_id,
        &Learned {
            volume_provider_id: volume,
            provider_server_id: Some(server.provider_id.clone()),
            location: status
                .as_ref()
                .map(|s| s.location.clone())
                .filter(|l| !l.is_empty()),
            size_name: status
                .as_ref()
                .map(|s| s.size_name.clone())
                .filter(|s| !s.is_empty()),
            ipv4: None,
            image_version: None,
        },
    )
    .await
    .ok()?;
    Some(server.provider_id.clone())
}

#[allow(clippy::too_many_lines, reason = "PS §7.4 H1, one step after another")]
/// `:hibernate` (decision 8): on Hetzner the server goes and the volume stays; on a backend
/// whose volume cannot outlive its VM (Proxmox destroys unreferenced disks) hibernation is a stop,
/// as on Kubernetes (PS §3.8). Either way the device and the certificate go.
async fn hibernate(
    svc: &Arc<Service>,
    pjob: &str,
    machine_id: &str,
    export: Option<VerifiedExport>,
    subject: Option<String>,
) {
    let Some(m) = svc.load(machine_id).await else {
        return;
    };
    let backend = match svc.backend_for(&m.target_id) {
        Ok(b) => b,
        Err(e) => return svc.finish(pjob, "failed", Some(&e.to_string())).await,
    };
    let fail = |step: &'static str, message: String| async move {
        svc.record(pjob, step, "failed", Some(&message)).await;
        svc.finish(pjob, "failed", Some(&message)).await;
    };
    // Admitted for a running or stopped machine: anything else changed under the job.
    if !matches!(m.state, MachineState::Running | MachineState::Stopped) {
        let message = format!(
            "the machine is `{}`, not running or stopped",
            mstore::state_str(m.state)
        );
        return fail("check_state", message).await;
    }
    let r = mref(&m);
    if m.state == MachineState::Running {
        let stopped = async {
            let h = backend
                .stop(
                    &r,
                    StopMode::Graceful {
                        timeout: Duration::from_secs(90),
                    },
                    idem(&format!("{pjob}.stop")),
                )
                .await?;
            if let Ok(OpOutcome::Succeeded) = backend.wait(&h, Duration::from_secs(95)).await {
                Ok(())
            } else {
                let h = backend
                    .stop(&r, StopMode::Force, idem(&format!("{pjob}.force")))
                    .await?;
                backend
                    .wait(&h, svc.settings.driver.running_timeout())
                    .await
                    .map(|_| ())
            }
        }
        .await;
        if let Err(e) = stopped {
            return fail("power_off", e.to_string()).await;
        }
        svc.record(pjob, "power_off", "done", None).await;
        // The row follows the provider: a later failure leaves a stopped machine, not a running one.
        svc.transition(
            &m,
            MachineState::Stopped,
            Some(("machine.stopped", json!({ "by": "hibernate" }))),
            pjob,
        )
        .await;
    }
    // The device and the role go first: a failure here leaves a stopped machine (`:hibernate`
    // again) with nothing deleted.
    if let Err(e) = crate::identity::forget(svc, &m).await {
        return fail("forget_identity", e).await;
    }
    if let Some(mut c) = svc.conn().await {
        let _ = sqlx::query(
            "UPDATE p_provisioner.identity_certs SET revoked_at = now() WHERE machine_id = $1 AND revoked_at IS NULL",
        )
        .bind(&m.machine_id)
        .execute(&mut *c)
        .await;
    }
    svc.record(pjob, "forget_identity", "done", None).await;
    let keeps_volume = m.backend == "hetzner";
    let mut audit_id = None;
    if keeps_volume {
        // The volume is known before the server goes: a failed lookup stops here.
        let volume = match &m.volume_provider_id {
            Some(v) => v.clone(),
            None => match backend.find_by_labels(&machine_selector(&m)).await {
                Ok(found) => {
                    if let Some(v) = found.into_iter().find(|r| r.kind == "volume") {
                        v.provider_id
                    } else {
                        return fail(
                            "detach_volume",
                            "the machine's data volume was not found; hibernation keeps it, so the server stays"
                                .to_owned(),
                        )
                        .await;
                    }
                }
                Err(e) => return fail("detach_volume", e.to_string()).await,
            },
        };
        {
            let v = &volume;
            if let Err(e) = backend
                .attach_volume(
                    Some(&r),
                    ever_one_provisioner_api::VolumeAttach::Detach(VolumeRef {
                        provider_id: v.clone(),
                        name: String::new(),
                    }),
                    idem(&format!("{pjob}.detach")),
                )
                .await
            {
                return fail("detach_volume", e.to_string()).await;
            }
            if let Some(mut c) = svc.conn().await {
                let _ = mstore::learn(
                    &mut c,
                    &m.machine_id,
                    &Learned {
                        volume_provider_id: Some(v.clone()),
                        ..Learned::default()
                    },
                )
                .await;
            }
        }
        svc.record(pjob, "detach_volume", "done", None).await;
        let req = DestroyRequest {
            target: DestroyTarget::Machine(r.clone()),
            reason: DestroyReason::Hibernate,
            approval_ids: Vec::new(),
            export_ref: export.as_ref().map(|e| e.export_id.clone()),
        };
        let confirmed = match backend.destroy(req, idem(&format!("{pjob}.destroy"))).await {
            Ok(receipt) => receipt.provider_confirmed_absent,
            Err(e) => return fail("delete_compute", e.to_string()).await,
        };
        svc.record(pjob, "delete_compute", "done", None).await;
        let audit = DestroyAudit {
            audit_id: crate::mint("dau"),
            subject,
            reason: "hibernate".to_owned(),
            mode: "hibernate".to_owned(),
            export_id: export.as_ref().map(|e| e.export_id.clone()),
            verified_sha256_ciphertext: export
                .as_ref()
                .map(|e| e.verified_sha256_ciphertext.clone()),
            retention_until: export.as_ref().map(|e| e.retention_until),
            approval_refs: Vec::new(),
            provider_confirmed_absent: confirmed,
        };
        if let Some(mut c) = svc.conn().await
            && let Err(error) = mstore::destroy_audit(&mut c, &m, &audit).await
        {
            tracing::error!(%error, machine = %m.machine_id, "provisioner: hibernate audit");
        }
        audit_id = Some(audit.audit_id);
    }
    let m = svc.load(&m.machine_id).await.unwrap_or(m);
    svc.transition(
        &m,
        MachineState::Hibernated,
        Some((
            "machine.hibernated",
            json!({
                "mode": if keeps_volume { "server_deleted" } else { "stopped" },
                "volume_id": m.volume_provider_id,
                "export_id": export.as_ref().map(|e| e.export_id.clone()),
                "audit_id": audit_id,
            }),
        )),
        pjob,
    )
    .await;
    svc.finish(pjob, "succeeded", None).await;
}

/// Success, or PS §7.3's compensation: destroy what never held a workspace, `machine.failed {step, code}`.
async fn conclude(svc: &Arc<Service>, pjob: &str, m: &MachineRow, outcome: Result<(), Failure>) {
    match outcome {
        Ok(()) => svc.finish(pjob, "succeeded", None).await,
        Err(f) => {
            tracing::warn!(machine = %m.machine_id, step = f.step, code = %f.code, "provisioner: provisioning failed");
            svc.record(pjob, f.step, "failed", Some(&f.message)).await;
            if f.created
                && !svc.settings.keep_failed_machines
                && let Ok(backend) = svc.backend_for(&m.target_id)
            {
                compensate(backend.as_ref(), m, pjob).await;
            }
            // A resumed Hetzner machine that failed goes back to hibernated: its predecessor's
            // volume is kept (compensation removes only what carries this machine's label) and
            // `:resume` may run again (spec 018 decision 26).
            let resumable = m.predecessor_machine_id.is_some()
                && m.backend == "hetzner"
                && (!f.created || !svc.settings.keep_failed_machines);
            svc.transition(
                m,
                if resumable {
                    MachineState::Hibernated
                } else {
                    MachineState::Failed
                },
                Some((
                    "machine.failed",
                    json!({ "step": f.step, "code": f.code, "resumable": resumable }),
                )),
                pjob,
            )
            .await;
            svc.finish(pjob, "failed", Some(&f.message)).await;
            if let Some(batch) = &m.batch_id {
                abort_batch(svc, batch, m, pjob).await;
            }
        }
    }
}

/// The failure of a member whose `all_or_nothing` batch lost another member.
fn batch_failure(created: bool) -> Failure {
    Failure {
        step: "batch",
        code: "batch_member_failed".into(),
        message: "another member of this all_or_nothing batch failed (PS §7.10)".into(),
        created,
    }
}

/// Whether the machine's `all_or_nothing` batch already lost a member.
async fn aborted(svc: &Arc<Service>, m: &MachineRow) -> bool {
    let Some(batch) = &m.batch_id else {
        return false;
    };
    let Some(mut c) = svc.conn().await else {
        return false;
    };
    mstore::batch_aborted(&mut c, batch).await.unwrap_or(false)
}

/// PS §7.10 `all_or_nothing`: members still being created stop at their next step (and are
/// compensated: they never ran). A member that already runs may have enrolled and may hold a
/// workspace, so it is not destroyed: an `eval` machine is compensated, any other is powered off
/// and left `stopped` for its caller (archive or start it). A member with a
/// job of its own is left to that job.
async fn abort_batch(svc: &Arc<Service>, batch: &str, failed: &MachineRow, pjob: &str) {
    let Some(mut c) = svc.conn().await else {
        return;
    };
    let members = match mstore::batch_members_locked(&mut c, &failed.caller, batch).await {
        Ok(Some(members)) => members,
        Ok(None) => return,
        Err(error) => {
            tracing::error!(%error, batch, "provisioner: aborting a batch");
            return;
        }
    };
    let mut affected = Vec::new();
    for sibling in members {
        if sibling.machine_id == failed.machine_id || sibling.state != MachineState::Running {
            continue;
        }
        if mstore::running_job(&mut c, &sibling.machine_id)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            continue;
        }
        affected.push(sibling);
    }
    // The steps below take connections of their own (and call the backend): none is held here.
    drop(c);
    for sibling in affected {
        tracing::warn!(machine = %sibling.machine_id, batch, "provisioner: all_or_nothing batch lost a member");
        if sibling.mode == Mode::Eval && !sibling.identity_issued {
            if !svc.settings.keep_failed_machines
                && let Ok(backend) = svc.backend_for(&sibling.target_id)
            {
                compensate(
                    backend.as_ref(),
                    &sibling,
                    &format!("{pjob}.{}", sibling.machine_id),
                )
                .await;
            }
            svc.transition(
                &sibling,
                MachineState::Failed,
                Some((
                    "machine.failed",
                    json!({ "step": "batch", "code": "batch_member_failed" }),
                )),
                pjob,
            )
            .await;
            continue;
        }
        let stop = crate::mint("pjob");
        let row = mstore::JobRow {
            pjob_id: stop.clone(),
            caller: sibling.caller.clone(),
            tenant_id: sibling.tenant_id.clone(),
            kind: "machine.stop".to_owned(),
            machine_id: Some(sibling.machine_id.clone()),
            state: "running".to_owned(),
            steps: json!([]),
            last_error: None,
        };
        let inserted = match svc.conn().await {
            Some(mut c) => mstore::insert_job(&mut c, &row).await.is_ok(),
            None => false,
        };
        if inserted {
            power(
                svc,
                &stop,
                &sibling.machine_id,
                false,
                true,
                Duration::from_secs(30),
            )
            .await;
        }
    }
}

/// Destroys every resource labelled with the machine (`ProvisionFailed`: no workspace ever existed).
async fn compensate(backend: &dyn Provisioner, m: &MachineRow, pjob: &str) {
    let selector = machine_selector(m);
    let found = match backend.find_by_labels(&selector).await {
        Ok(found) => found,
        Err(error) => {
            tracing::error!(%error, machine = %m.machine_id, "provisioner: compensation lookup");
            return;
        }
    };
    let kind = kind_of(&m.backend);
    let wanted = machine_label(m);
    // Machines first, then their volumes (Hetzner volumes must be detached).
    let mut ordered: Vec<ProviderResource> = found
        .into_iter()
        .filter(|r| r.labels.get(&key("machine")) == Some(&wanted))
        .collect();
    ordered.sort_by_key(|r| u8::from(r.kind != "server" && r.kind != "vm"));
    for (i, r) in ordered.iter().enumerate() {
        let target = match r.kind.as_str() {
            "server" | "vm" => DestroyTarget::Machine(MachineRef {
                provider: kind.clone(),
                provider_id: r.provider_id.clone(),
                machine_id: m.machine_id.clone(),
            }),
            "volume" => DestroyTarget::Volume(VolumeRef {
                provider_id: r.provider_id.clone(),
                name: String::new(),
            }),
            _ => continue,
        };
        let req = DestroyRequest {
            target,
            reason: DestroyReason::ProvisionFailed,
            approval_ids: Vec::new(),
            export_ref: None,
        };
        if let Err(error) = backend
            .destroy(req, idem(&format!("{pjob}.compensate.{i}")))
            .await
        {
            tracing::error!(%error, machine = %m.machine_id, resource = %r.provider_id, "provisioner: compensation destroy");
        }
    }
}

async fn power(
    svc: &Arc<Service>,
    pjob: &str,
    machine_id: &str,
    start: bool,
    force: bool,
    timeout: Duration,
) {
    let Some(m) = svc.load(machine_id).await else {
        return;
    };
    let backend = match svc.backend_for(&m.target_id) {
        Ok(b) => b,
        Err(e) => return svc.finish(pjob, "failed", Some(&e.to_string())).await,
    };
    let r = mref(&m);
    let step = if start { "power_on" } else { "power_off" };
    let result = async {
        if start {
            let h = backend.start(&r, idem(&format!("{pjob}.start"))).await?;
            backend
                .wait(&h, svc.settings.driver.running_timeout())
                .await
        } else {
            let mode = if force {
                StopMode::Force
            } else {
                StopMode::Graceful { timeout }
            };
            let h = backend
                .stop(&r, mode, idem(&format!("{pjob}.stop")))
                .await?;
            match backend.wait(&h, timeout + Duration::from_secs(5)).await {
                Ok(OpOutcome::Succeeded) => Ok(OpOutcome::Succeeded),
                // Graceful did not finish: power off (PS §7.4 S6).
                _ if !force => {
                    let h = backend
                        .stop(&r, StopMode::Force, idem(&format!("{pjob}.force")))
                        .await?;
                    backend
                        .wait(&h, svc.settings.driver.running_timeout())
                        .await
                }
                other => other,
            }
        }
    }
    .await;
    match result {
        Ok(OpOutcome::Succeeded) => {
            svc.record(pjob, step, "done", None).await;
            let (state, kind) = if start {
                (MachineState::Running, "machine.started")
            } else {
                (MachineState::Stopped, "machine.stopped")
            };
            svc.transition(&m, state, Some((kind, json!({}))), pjob)
                .await;
            svc.finish(pjob, "succeeded", None).await;
        }
        Ok(OpOutcome::Failed { code, message }) => {
            svc.record(pjob, step, "failed", Some(&message)).await;
            svc.finish(pjob, "failed", Some(&format!("{code}: {message}")))
                .await;
        }
        Err(e) => {
            svc.record(pjob, step, "failed", Some(&e.to_string())).await;
            svc.finish(pjob, "failed", Some(&e.to_string())).await;
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one destroy's facts, recorded in its audit row"
)]
async fn destroy(
    svc: &Arc<Service>,
    pjob: &str,
    machine_id: &str,
    reason: DestroyReason,
    mode: &str,
    approvals: Vec<String>,
    export: Option<VerifiedExport>,
    subject: Option<String>,
) {
    let Some(m) = svc.load(machine_id).await else {
        return;
    };
    let backend = match svc.backend_for(&m.target_id) {
        Ok(b) => b,
        Err(e) => return svc.finish(pjob, "failed", Some(&e.to_string())).await,
    };
    let export_ref = export.as_ref().map(|e| e.export_id.clone());
    let fail = |step: &'static str, message: String| async move {
        svc.record(pjob, step, "failed", Some(&message)).await;
        svc.finish(pjob, "failed", Some(&message)).await;
    };
    // Everything labelled with this machine (its ULID is unique), and nothing else: never another
    // machine of the same instance, tenant or caller.
    let found = match backend.find_by_labels(&machine_selector(&m)).await {
        Ok(found) => found,
        Err(e) => return fail("find_resources", e.to_string()).await,
    };
    let wanted = machine_label(&m);
    let ours: Vec<&ProviderResource> = found
        .iter()
        .filter(|r| r.labels.get(&key("machine")) == Some(&wanted))
        .collect();
    let mut machines: Vec<String> = ours
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "server" | "vm" | "pod"))
        .map(|r| r.provider_id.clone())
        .collect();
    if let Some(id) = &m.provider_server_id
        && !machines.contains(id)
        && m.state != MachineState::Hibernated
    {
        machines.push(id.clone());
    }
    let mut volumes: Vec<String> = ours
        .iter()
        .filter(|r| r.kind == "volume")
        .map(|r| r.provider_id.clone())
        .collect();
    // A resumed machine's volume carries its predecessor's label; the row names it (Hetzner only:
    // on Proxmox the data disk is the VM's own and goes with it). It held a workspace, so only
    // behind a verified export (or an eval runner's).
    if m.backend == "hetzner"
        && (export.is_some() || matches!(reason, DestroyReason::EvalRunner))
        && let Some(v) = &m.volume_provider_id
        && !volumes.contains(v)
    {
        volumes.push(v.clone());
    }
    let mut confirmed = true;
    let targets = machines
        .into_iter()
        .map(|provider_id| {
            DestroyTarget::Machine(MachineRef {
                provider: kind_of(&m.backend),
                provider_id,
                machine_id: m.machine_id.clone(),
            })
        })
        .chain(volumes.into_iter().map(|provider_id| {
            DestroyTarget::Volume(VolumeRef {
                provider_id,
                name: String::new(),
            })
        }));
    for (i, target) in targets.enumerate() {
        let step = if matches!(target, DestroyTarget::Machine(_)) {
            "delete_compute"
        } else {
            "delete_volume"
        };
        let req = DestroyRequest {
            target,
            reason,
            approval_ids: approvals.clone(),
            export_ref: export_ref.clone(),
        };
        match backend
            .destroy(req, idem(&format!("{pjob}.destroy.{i}")))
            .await
        {
            Ok(receipt) => confirmed &= receipt.provider_confirmed_absent,
            Err(e) => return fail(step, e.to_string()).await,
        }
    }
    svc.record(pjob, "delete_compute", "done", None).await;
    let audit = DestroyAudit {
        audit_id: crate::mint("dau"),
        subject,
        reason: reason_str(reason).to_owned(),
        mode: mode.to_owned(),
        export_id: export_ref,
        verified_sha256_ciphertext: export
            .as_ref()
            .map(|e| e.verified_sha256_ciphertext.clone()),
        retention_until: export.as_ref().map(|e| e.retention_until),
        approval_refs: approvals,
        provider_confirmed_absent: confirmed,
    };
    if let Some(mut c) = svc.conn().await
        && let Err(error) = mstore::destroy_audit(&mut c, &m, &audit).await
    {
        tracing::error!(%error, machine = %m.machine_id, "provisioner: destroy audit");
    }
    svc.transition(&m, MachineState::Deleted, Some(("machine.destroyed", json!({ "audit_id": audit.audit_id, "export_id": audit.export_id, "provider_confirmed_absent": confirmed }))), pjob).await;
    svc.finish(pjob, "succeeded", None).await;
}

/// The machine's own label value (`one.ever.co/machine`, as PS §1 labels write it).
fn machine_label(m: &MachineRow) -> String {
    label_value(
        m.machine_id
            .split_once('_')
            .map_or(m.machine_id.as_str(), |(_, r)| r),
    )
}

/// Every resource of one machine.
pub(crate) fn machine_selector(m: &MachineRow) -> LabelSelector {
    LabelSelector(BTreeMap::from([(key("machine"), machine_label(m))]))
}

/// The provision jobs a dead process left (spec 015 decision 18): resume past `create`, else fail.
pub(crate) async fn recover(svc: &Arc<Service>) {
    let Some(mut c) = svc.conn().await else {
        return;
    };
    let callers: Vec<String> = svc.settings.callers.keys().cloned().collect();
    let targets: Vec<String> = svc
        .settings
        .platform_targets
        .iter()
        .map(|t| t.target_id.clone())
        .collect();
    let orphans = match mstore::claim_orphans(&mut c, &callers, &targets).await {
        Ok(o) => o,
        Err(error) => {
            tracing::error!(%error, "provisioner: recovering jobs");
            return;
        }
    };
    drop(c);
    for job in orphans {
        let Some(machine_id) = job.machine_id.clone() else {
            continue;
        };
        let work = match job.kind.as_str() {
            "machine.provision" if mstore::step_done(&job.steps, "create_machine") => {
                Work::AwaitRunning {
                    pjob: job.pjob_id,
                    machine_id,
                }
            }
            "machine.provision" => Work::TokenLost {
                pjob: job.pjob_id,
                machine_id,
            },
            "machine.start" => Work::Power {
                pjob: job.pjob_id,
                machine_id,
                start: true,
                force: false,
                timeout: Duration::from_secs(90),
            },
            "machine.stop" => Work::Power {
                pjob: job.pjob_id,
                machine_id,
                start: false,
                force: false,
                timeout: Duration::from_secs(90),
            },
            other => {
                // A destroy is not re-run without its approvals and export in memory: a person retries it.
                tracing::warn!(pjob = %job.pjob_id, kind = other, "provisioner: an interrupted job is failed, not resumed");
                if let Some(mut c) = svc.conn().await {
                    let _ = mstore::finish_job(
                        &mut c,
                        &job.pjob_id,
                        "failed",
                        Some("interrupted by a restart; retry the request"),
                    )
                    .await;
                }
                continue;
            }
        };
        tracing::info!(?work, "provisioner: resuming an interrupted job");
        spawn(svc, work);
    }
}

/// The wire name of a destroy reason (the inverse of [`reason_of`]).
pub(crate) const fn reason_str(reason: DestroyReason) -> &'static str {
    match reason {
        DestroyReason::ProvisionFailed => "provision_failed",
        DestroyReason::EvalRunner => "eval_runner",
        DestroyReason::UpgradeOldMachine => "upgrade_old_machine",
        DestroyReason::Hibernate => "hibernate",
        DestroyReason::Offboarding => "offboarding",
        DestroyReason::Wipe => "wipe",
        DestroyReason::Trial => "trial",
        DestroyReason::Incident => "incident",
    }
}

/// A destroy reason from its wire name (`trial_end` is `trial`).
pub(crate) fn reason_of(reason: &str) -> Option<DestroyReason> {
    Some(match reason {
        "provision_failed" => DestroyReason::ProvisionFailed,
        "eval_runner" => DestroyReason::EvalRunner,
        "upgrade_old_machine" => DestroyReason::UpgradeOldMachine,
        "hibernate" => DestroyReason::Hibernate,
        "offboarding" => DestroyReason::Offboarding,
        "wipe" => DestroyReason::Wipe,
        "trial" | "trial_end" => DestroyReason::Trial,
        "incident" => DestroyReason::Incident,
        _ => return None,
    })
}
