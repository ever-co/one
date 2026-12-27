//! The Proxmox VE backend of one target (provisioning spec §3.6; spec 015 decision 10).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_platform_api::provisioner::CostModel;
use ever_one_provisioner_api::cloudinit::ENROLL_TOML_PATH;
use ever_one_provisioner_api::labels::{
    description_line, idem_label, key, matches, parse_description, proxmox_tags, tag,
};
use ever_one_provisioner_api::{
    CapacityReport, CostBasis, CreateMachine, DestroyReceipt, DestroyRequest, DestroyTarget,
    EnrollmentDelivery, IdempotencyKey, ImageFormat, ImageRef, ImageSelector, Isolation,
    LabelSelector, Labels, Machine, MachineRef, MachineSize, MachineState, MachineStatus,
    NetworkMode, OpHandle, OpOutcome, Placement, PriceQuote, ProviderKind, ProviderResource,
    ProvisionError, ProvisionResult, Provisioner, ResizeTarget, RestoreRequest, SecretString,
    Snapshot, SnapshotRef, SnapshotRequest, StopMode, TargetConfig, VerifyCheck, VerifyReport,
    VolumeAttach, VolumeAttachment, VolumeRef, rules,
};
use reqwest::Method;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::api::Api;

/// The settings of one Proxmox target (`TargetSpec.config`, PS §2C / §3.6). Unknown keys are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TargetSettings {
    /// `https://<node or VIP>:8006/api2/json`.
    pub api_url: String,
    /// The variable holding the token id (`ever-one-provisioner@pve!worker`).
    pub token_id_env: String,
    /// The variable holding the token secret.
    pub token_secret_env: String,
    /// The variable holding the pinned certificate fingerprint.
    pub tls_fingerprint_env: String,
    /// The fingerprint itself (not a secret), when not in the environment.
    pub tls_fingerprint: Option<String>,
    /// The pool every agent VM and template lives in.
    pub pool: String,
    /// VMIDs for instances (`7000-7999`).
    pub vmid_range: String,
    /// VMIDs for templates (`6900-6999`).
    pub templates_vmid_range: String,
    /// The storage for root and data disks.
    pub storage: String,
    /// The SDN zone.
    pub sdn_zone: String,
    /// The `VNet` agent VMs attach to.
    pub vnet: String,
    /// Candidate nodes (empty = every online node).
    pub nodes: Vec<String>,
    /// Nodes never used.
    pub excluded_nodes: Vec<String>,
    /// The pool's running-VM guard (PS §9.2).
    pub max_concurrent_vms: u32,
    /// The cluster security group of agent VMs.
    pub security_group: String,
    /// `prod`, `stage` or `dev`.
    pub env: String,
    /// The target's cost model (a rate card, PS §2C).
    pub cost_model: Option<CostModel>,
    /// A VM outside the pool the negative permission probe reads (must answer 403).
    pub negative_probe_vmid: u32,
    /// How long the guest agent may take to answer after a start (PS §5.3: 10 min).
    pub agent_timeout_s: u64,
}

impl Default for TargetSettings {
    fn default() -> Self {
        Self {
            api_url: String::new(),
            token_id_env: crate::DEFAULT_TOKEN_ID_ENV.to_owned(),
            token_secret_env: crate::DEFAULT_TOKEN_SECRET_ENV.to_owned(),
            tls_fingerprint_env: crate::DEFAULT_FINGERPRINT_ENV.to_owned(),
            tls_fingerprint: None,
            pool: "ever-agents".to_owned(),
            vmid_range: "7000-7999".to_owned(),
            templates_vmid_range: "6900-6999".to_owned(),
            storage: "ceph-vm".to_owned(),
            sdn_zone: "evagent".to_owned(),
            vnet: "evagnt0".to_owned(),
            nodes: Vec::new(),
            excluded_nodes: Vec::new(),
            max_concurrent_vms: 6,
            security_group: "ever-agent".to_owned(),
            // Fail closed: a target that does not say it is dev or stage gets prod's approval rule.
            env: "prod".to_owned(),
            cost_model: None,
            negative_probe_vmid: 8001,
            agent_timeout_s: 600,
        }
    }
}

/// Parses `7000-7999`.
///
/// # Errors
/// [`ProvisionError::InvalidRequest`] for anything else.
pub fn range(text: &str) -> ProvisionResult<(u32, u32)> {
    let bad =
        || ProvisionError::InvalidRequest(format!("`{text}` is not a VMID range like 7000-7999"));
    let (a, b) = text.split_once('-').ok_or_else(bad)?;
    let (a, b): (u32, u32) = (
        a.trim().parse().map_err(|_| bad())?,
        b.trim().parse().map_err(|_| bad())?,
    );
    if a > b || a < 100 {
        return Err(bad());
    }
    Ok((a, b))
}

/// Percent-encodes a path segment (UPIDs carry `!` and `@`).
pub(crate) fn encode(segment: &str) -> String {
    segment
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' => {
                char::from(b).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Timings of the backend.
#[derive(Debug, Clone, Copy)]
pub struct Timings {
    /// A task's limit.
    pub task: Duration,
    /// A delete's limit (PS §3.2: 5 min).
    pub delete: Duration,
}

/// One Proxmox target.
pub struct ProxmoxBackend {
    api: Api,
    target_id: String,
    settings: TargetSettings,
    timings: Timings,
}

impl std::fmt::Debug for ProxmoxBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxmoxBackend")
            .field("target_id", &self.target_id)
            .field("api", &self.api)
            .finish_non_exhaustive()
    }
}

const NOOP: &str = "noop";

fn noop() -> OpHandle {
    OpHandle {
        provider_op_id: NOOP.to_owned(),
        node: None,
        started_at: OffsetDateTime::now_utc(),
    }
}

fn task(upid: &Value) -> OpHandle {
    let upid = upid.as_str().unwrap_or(NOOP).to_owned();
    OpHandle {
        node: upid.split(':').nth(1).map(str::to_owned),
        provider_op_id: upid,
        started_at: OffsetDateTime::now_utc(),
    }
}

fn vmid_of(provider_id: &str) -> ProvisionResult<u32> {
    provider_id
        .split(['/', ':'])
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| ProvisionError::InvalidRequest(format!("`{provider_id}` is not a VMID")))
}

/// The disk slot of a Proxmox volume id (`<vmid>:<slot>`): a data drive `scsiN` (N ≥ 1, never the root
/// `scsi0`) or a detached `unusedN` — nothing else reaches a config `delete` list.
fn disk_key(provider_id: &str) -> ProvisionResult<String> {
    let slot = provider_id.split_once(':').map_or("scsi1", |(_, d)| d);
    let digits = |n: &str| !n.is_empty() && n.len() <= 2 && n.bytes().all(|b| b.is_ascii_digit());
    let ok = slot
        .strip_prefix("scsi")
        .is_some_and(|n| digits(n) && n != "0")
        || slot.strip_prefix("unused").is_some_and(digits);
    if ok {
        Ok(slot.to_owned())
    } else {
        Err(ProvisionError::InvalidRequest(format!(
            "`{slot}` is not a data disk slot"
        )))
    }
}

fn tags_of(row: &Value) -> Vec<String> {
    row["tags"]
        .as_str()
        .unwrap_or_default()
        .split([';', ',', ' '])
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `img-2026-10-1` → `2026.10.1`.
fn version_of_tag(tag: &str) -> Option<String> {
    let rest = tag.strip_prefix("img-")?;
    let parts: Vec<&str> = rest.split('-').collect();
    (parts.len() >= 2 && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit())))
        .then(|| parts.join("."))
}

const GB: u64 = 1024 * 1024 * 1024;

impl ProxmoxBackend {
    /// A backend for one target.
    #[must_use]
    pub fn new(
        api: Api,
        target: &TargetConfig,
        settings: TargetSettings,
        timings: Timings,
    ) -> Self {
        Self {
            api,
            target_id: target.target_id.clone(),
            settings,
            timings,
        }
    }

    async fn resources(&self) -> ProvisionResult<Vec<Value>> {
        Ok(self
            .api
            .get("/cluster/resources?type=vm")
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    async fn pool_members(&self) -> ProvisionResult<Vec<Value>> {
        let pools = self
            .api
            .get(&format!("/pools?poolid={}", encode(&self.settings.pool)))
            .await?;
        Ok(pools
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|p| p["poolid"] == self.settings.pool.as_str())
            })
            .and_then(|p| p["members"].as_array().cloned())
            .unwrap_or_default())
    }

    /// The VM's node and resource row; `None` when the cluster does not list it.
    async fn locate(&self, vmid: u32) -> ProvisionResult<Option<(String, Value)>> {
        Ok(self
            .resources()
            .await?
            .into_iter()
            .find(|r| r["vmid"].as_u64() == Some(u64::from(vmid)))
            .map(|r| (r["node"].as_str().unwrap_or_default().to_owned(), r)))
    }

    async fn node_of(&self, vmid: u32) -> ProvisionResult<String> {
        self.locate(vmid)
            .await?
            .map(|(n, _)| n)
            .ok_or_else(|| ProvisionError::NotFound(format!("VM {vmid}")))
    }

    async fn wait_upid(&self, upid: &Value, limit: Duration) -> ProvisionResult<()> {
        let Some(upid) = upid.as_str() else {
            return Ok(());
        };
        match self.api.wait_task(upid, limit).await? {
            Ok(()) => Ok(()),
            Err(exit) => Err(crate::api::map_error(500, &exit, None)),
        }
    }

    async fn status_row(&self, vmid: u32) -> ProvisionResult<MachineStatus> {
        let Some((node, row)) = self.locate(vmid).await? else {
            return Ok(MachineStatus {
                state: MachineState::Missing,
                location: String::new(),
                size_name: String::new(),
                image_id: String::new(),
                protection: false,
                volumes: Vec::new(),
                provider_raw: "absent".to_owned(),
            });
        };
        let current = self
            .api
            .get(&format!("/nodes/{node}/qemu/{vmid}/status/current"))
            .await?;
        let config = self
            .api
            .get(&format!("/nodes/{node}/qemu/{vmid}/config"))
            .await?;
        let state = match (current["lock"].as_str(), current["status"].as_str()) {
            (Some("clone" | "create"), _) => MachineState::Creating,
            (Some("destroyed"), _) => MachineState::Deleting,
            (_, Some("running")) => MachineState::Running,
            (_, Some("stopped")) => MachineState::Off,
            _ => MachineState::Unknown,
        };
        let volumes = config
            .as_object()
            .map(|o| {
                o.keys()
                    .filter(|k| {
                        k.starts_with("scsi") && k.as_str() != "scsi0" && k.as_str() != "scsihw"
                    })
                    .map(|k| VolumeRef {
                        provider_id: format!("{vmid}:{k}"),
                        name: String::new(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(MachineStatus {
            state,
            location: node,
            size_name: format!(
                "{}c/{}m",
                config["cores"]
                    .as_str()
                    .map_or_else(|| config["cores"].to_string(), str::to_owned),
                config["memory"]
                    .as_str()
                    .map_or_else(|| config["memory"].to_string(), str::to_owned)
            ),
            image_id: String::new(),
            protection: config["protection"].as_str() == Some("1") || config["protection"] == 1,
            volumes,
            provider_raw: row["status"].as_str().unwrap_or_default().to_owned(),
        })
    }

    async fn machine(&self, vmid: u32, machine_id: &str) -> ProvisionResult<Machine> {
        let status = self.status_row(vmid).await?;
        let labels = match self.locate(vmid).await? {
            Some((node, _)) => {
                let config = self
                    .api
                    .get(&format!("/nodes/{node}/qemu/{vmid}/config"))
                    .await?;
                config["description"]
                    .as_str()
                    .and_then(parse_description)
                    .unwrap_or_default()
            }
            None => Labels::new(),
        };
        Ok(Machine {
            r#ref: MachineRef {
                provider: ProviderKind::Proxmox,
                provider_id: vmid.to_string(),
                machine_id: machine_id.to_owned(),
            },
            status,
            // Every VM leaves through the node's SNAT; the provider gives it no public address (PS §5.3).
            ipv4: None,
            ipv6: None,
            created_at: OffsetDateTime::now_utc(),
            labels,
        })
    }

    async fn pick_node(&self, ram_gb: u16) -> ProvisionResult<String> {
        let nodes = self.api.get("/nodes").await?;
        let want = u64::from(ram_gb) * GB;
        nodes
            .as_array()
            .into_iter()
            .flatten()
            .filter(|n| n["status"] == "online")
            .filter_map(|n| {
                let name = n["node"].as_str()?.to_owned();
                let free = n["maxmem"].as_u64()?.saturating_sub(n["mem"].as_u64()?);
                Some((name, free))
            })
            .filter(|(name, _)| {
                self.settings.nodes.is_empty() || self.settings.nodes.contains(name)
            })
            .filter(|(name, _)| !self.settings.excluded_nodes.contains(name))
            .filter(|(_, free)| *free >= want)
            .max_by_key(|(_, free)| *free)
            .map(|(name, _)| name)
            .ok_or_else(|| ProvisionError::CapacityUnavailable {
                location: "proxmox nodes".into(),
                size: format!("{ram_gb} GB RAM"),
            })
    }

    async fn running_in_pool(&self) -> ProvisionResult<u32> {
        let n = self
            .pool_members()
            .await?
            .iter()
            .filter(|m| m["template"] != 1 && m["status"] == "running")
            .count();
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// A VM an earlier attempt of the same key left: by its idem tag, else (a crash between clone
    /// and config) by its name and the idem marker in its description. It must be this machine's.
    async fn adoptable(
        &self,
        idem_tag: &str,
        idem_hash: &str,
        req: &CreateMachine,
    ) -> ProvisionResult<Option<(u32, String)>> {
        let (lo, hi) = range(&self.settings.vmid_range)?;
        let candidates: Vec<(u32, String, bool)> = self
            .pool_members()
            .await?
            .iter()
            .filter(|m| m["template"] != 1)
            .filter_map(|m| {
                let vmid = u32::try_from(m["vmid"].as_u64()?).ok()?;
                let tagged = tags_of(m).iter().any(|t| t == idem_tag);
                let named = m["name"].as_str() == Some(req.hostname.as_str());
                ((lo..=hi).contains(&vmid) && (tagged || named)).then(|| {
                    (
                        vmid,
                        m["node"].as_str().unwrap_or_default().to_owned(),
                        tagged,
                    )
                })
            })
            .collect();
        for (vmid, node, _) in candidates {
            let config = self
                .api
                .get(&format!("/nodes/{node}/qemu/{vmid}/config"))
                .await?;
            let description = config["description"].as_str().unwrap_or_default();
            if !description.contains(idem_hash) {
                continue;
            }
            if let Some(labels) = parse_description(description)
                && labels.get(&key("machine")) != req.labels.get(&key("machine"))
            {
                return Err(ProvisionError::IdempotencyMismatch(format!(
                    "VM {vmid} belongs to another machine"
                )));
            }
            return Ok(Some((vmid, node)));
        }
        Ok(None)
    }

    /// The VM, if it is an agent VM this provisioner manages: in the pool, in the instance range,
    /// not a template, and (when known) labelled with this machine.
    async fn owned_vm(
        &self,
        vmid: u32,
        machine_id: &str,
    ) -> ProvisionResult<Option<(String, Value)>> {
        let refuse = |why: &str| {
            ProvisionError::protected("delete_protection", &format!("VM {vmid}: {why}"))
        };
        let (lo, hi) = range(&self.settings.vmid_range)?;
        let Some((node, row)) = self.locate(vmid).await? else {
            return Ok(None);
        };
        if !(lo..=hi).contains(&vmid) {
            return Err(refuse("outside the instance VMID range"));
        }
        if row["template"] == 1 || row["pool"].as_str() != Some(self.settings.pool.as_str()) {
            return Err(refuse("a template, or outside the agent pool"));
        }
        let config = self
            .api
            .get(&format!("/nodes/{node}/qemu/{vmid}/config"))
            .await?;
        let labels = config["description"]
            .as_str()
            .and_then(parse_description)
            .unwrap_or_default();
        let wanted = machine_id.split_once('_').map_or(machine_id, |(_, r)| r);
        if labels.get(&key("managed-by")).map(String::as_str) != Some("ever-one-provisioner")
            || (!machine_id.is_empty()
                && labels.get(&key("machine")).map(String::as_str) != Some(wanted))
        {
            return Err(refuse("not labelled as this provisioner's machine"));
        }
        Ok(Some((node, row)))
    }

    async fn agent_ready(&self, node: &str, vmid: u32) -> ProvisionResult<()> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.settings.agent_timeout_s);
        loop {
            match self
                .api
                .post(&format!("/nodes/{node}/qemu/{vmid}/agent/ping"), &json!({}))
                .await
            {
                Ok(_) => return Ok(()),
                Err(ProvisionError::ProviderUnavailable(_) | ProvisionError::Conflict(_))
                    if tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(self.api.poll).await;
                }
                Err(ProvisionError::ProviderUnavailable(m)) => {
                    return Err(ProvisionError::Timeout(format!(
                        "guest agent of VM {vmid}: {m}"
                    )));
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn write_enroll(
        &self,
        node: &str,
        vmid: u32,
        enroll: &SecretString,
    ) -> ProvisionResult<()> {
        self.agent_ready(node, vmid).await?;
        self.api
            .post(
                &format!("/nodes/{node}/qemu/{vmid}/agent/file-write"),
                &json!({ "file": ENROLL_TOML_PATH, "content": enroll.expose() }),
            )
            .await?;
        Ok(())
    }

    async fn firewall(&self, node: &str, vmid: u32, allow: bool) -> ProvisionResult<()> {
        let base = format!("/nodes/{node}/qemu/{vmid}/firewall");
        self.api
            .put(
                &format!("{base}/options"),
                &json!({ "enable": 1, "policy_in": "DROP", "policy_out": "DROP" }),
            )
            .await?;
        let rules = self.api.get(&format!("{base}/rules")).await?;
        let groups: Vec<u64> = rules
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| {
                r["type"] == "group" && r["action"] == self.settings.security_group.as_str()
            })
            .filter_map(|r| r["pos"].as_u64())
            .collect();
        if allow && groups.is_empty() {
            self.api
                .post(
                    &format!("{base}/rules"),
                    &json!({ "type": "group", "action": self.settings.security_group, "enable": 1,
                "comment": "agent VMs: internet ports only, no LAN (PS §3.6)" }),
                )
                .await?;
        }
        if !allow {
            for pos in groups.into_iter().rev() {
                self.api
                    .call(Method::DELETE, &format!("{base}/rules/{pos}"), None)
                    .await?;
            }
        }
        // Deny-all also takes the NIC down: a policy change leaves established connections alive.
        let config = self
            .api
            .get(&format!("/nodes/{node}/qemu/{vmid}/config"))
            .await?;
        if let Some(net0) = config["net0"].as_str() {
            let mut parts: Vec<String> = net0
                .split(',')
                .filter(|p| !p.starts_with("link_down="))
                .map(str::to_owned)
                .collect();
            if !allow {
                parts.push("link_down=1".to_owned());
            }
            let wanted = parts.join(",");
            if wanted != net0 {
                self.api
                    .put(
                        &format!("/nodes/{node}/qemu/{vmid}/config"),
                        &json!({ "net0": wanted }),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    fn rate_card(&self) -> Option<&ever_one_platform_api::provisioner::RateCard> {
        self.settings
            .cost_model
            .as_ref()
            .and_then(|c| c.rate_card.as_ref())
    }
}

#[async_trait]
#[allow(
    clippy::too_many_lines,
    reason = "PS §3.6, one Proxmox call table per method"
)]
impl Provisioner for ProxmoxBackend {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Proxmox
    }

    #[allow(clippy::too_many_lines, reason = "PS §3.6 create, step by step")]
    async fn create(&self, req: CreateMachine, idem: IdempotencyKey) -> ProvisionResult<Machine> {
        if !req.volumes.is_empty() {
            return Err(ProvisionError::Unsupported(
                "re-attaching kept disks at create (Proxmox moves them with move_disk)".into(),
            ));
        }
        let idem_hash = idem_label(&idem);
        let idem_tag = tag(&format!("idem-{idem_hash}"));
        let mut labels = req.labels.clone();
        labels.insert(key("idem"), idem_hash.clone());
        let mut tags = proxmox_tags(&labels);
        if !tags.contains(&idem_tag) {
            tags.push(idem_tag.clone());
        }
        // An earlier attempt of the same key may have cloned (and configured) the VM already: adopt it
        // and run the idempotent tail again, so it never stays without its firewall or protection.
        let (vmid, node) = if let Some((vmid, node)) =
            self.adoptable(&idem_tag, &idem_hash, &req).await?
        {
            (vmid, node)
        } else {
            if self.running_in_pool().await? >= self.settings.max_concurrent_vms {
                return Err(ProvisionError::QuotaExceeded {
                    resource: format!(
                        "{} running VMs in pool {}",
                        self.settings.max_concurrent_vms, self.settings.pool
                    ),
                });
            }
            let (source, snapname) = match req.image.provider_image.split_once('@') {
                Some((v, s)) => (v.to_owned(), Some(s.to_owned())),
                None => (req.image.provider_image.clone(), None),
            };
            let template = vmid_of(&source)?;
            let template_node = self.node_of(template).await?;
            let node = self.pick_node(req.size.ram_gb).await?;
            let (lo, hi) = range(&self.settings.vmid_range)?;
            let mut used: BTreeSet<u32> = self
                .resources()
                .await?
                .iter()
                .filter_map(|r| r["vmid"].as_u64())
                .filter_map(|v| u32::try_from(v).ok())
                .collect();
            let mut vmid = None;
            for _ in 0..5 {
                let candidate = (lo..=hi).find(|v| !used.contains(v)).ok_or_else(|| {
                    ProvisionError::QuotaExceeded {
                        resource: format!("VMIDs {}", self.settings.vmid_range),
                    }
                })?;
                // The idem marker travels with the clone itself, so a crash before `config` leaves a VM
                // a retry finds (by name and description) instead of cloning a second one.
                let mut body = json!({ "newid": candidate, "name": req.hostname, "pool": self.settings.pool, "full": 1,
                                       "storage": self.settings.storage, "target": node,
                                       "description": format!("ever-agent-idem:{idem_hash}") });
                if let Some(s) = &snapname {
                    body["snapname"] = json!(s);
                }
                match self
                    .api
                    .post(
                        &format!("/nodes/{template_node}/qemu/{template}/clone"),
                        &body,
                    )
                    .await
                {
                    Ok(upid) => {
                        self.wait_upid(&upid, self.timings.task).await?;
                        vmid = Some(candidate);
                        break;
                    }
                    // A VMID the token cannot see is taken by another guest: try the next one.
                    Err(ProvisionError::InvalidRequest(m)) if m.contains("already exists") => {
                        used.insert(candidate);
                    }
                    Err(e) => return Err(e),
                }
            }
            (
                vmid.ok_or_else(|| ProvisionError::QuotaExceeded {
                    resource: "free VMIDs".into(),
                })?,
                node,
            )
        };
        let current = self
            .api
            .get(&format!("/nodes/{node}/qemu/{vmid}/config"))
            .await?;
        let serial = base64::engine::general_purpose::STANDARD.encode(req.instance_id.as_bytes());
        let mut config = json!({
            "cores": req.size.vcpu, "memory": u64::from(req.size.ram_gb) * 1024,
            "net0": format!("virtio,bridge={},firewall=1", self.settings.vnet),
            "ipconfig0": "ip=dhcp",
            // The SMBIOS serial is the enrollment binding (IA §3.1).
            "smbios1": format!("base64=1,serial={serial}"),
            "tags": tags.join(";"),
            "description": description_line(&labels),
            "agent": "enabled=1", "onboot": 0, "protection": 1,
        });
        if let Some(dv) = &req.data_volume
            && current.get("scsi1").is_none()
        {
            config["scsi1"] = json!(format!(
                "{}:{},discard=on,ssd=1",
                self.settings.storage, dv.size_gb
            ));
        }
        let upid = self
            .api
            .post(&format!("/nodes/{node}/qemu/{vmid}/config"), &config)
            .await?;
        self.wait_upid(&upid, self.timings.task).await?;
        self.firewall(&node, vmid, true).await?;
        if req.start {
            if self
                .locate(vmid)
                .await?
                .is_some_and(|(_, row)| row["status"] != "running")
            {
                let upid = self
                    .api
                    .post(
                        &format!("/nodes/{node}/qemu/{vmid}/status/start"),
                        &json!({}),
                    )
                    .await?;
                self.wait_upid(&upid, self.timings.task).await?;
            }
            // The Proxmox equivalent of user-data (PS §5.3).
            self.write_enroll(&node, vmid, &req.enroll_toml).await?;
        }
        self.machine(vmid, &req.machine_id).await
    }

    async fn start(&self, m: &MachineRef, _idem: IdempotencyKey) -> ProvisionResult<OpHandle> {
        let vmid = vmid_of(&m.provider_id)?;
        let (node, row) = self
            .locate(vmid)
            .await?
            .ok_or_else(|| ProvisionError::NotFound(format!("VM {vmid}")))?;
        if row["status"] == "running" {
            return Ok(noop());
        }
        Ok(task(
            &self
                .api
                .post(
                    &format!("/nodes/{node}/qemu/{vmid}/status/start"),
                    &json!({}),
                )
                .await?,
        ))
    }

    async fn stop(
        &self,
        m: &MachineRef,
        mode: StopMode,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let vmid = vmid_of(&m.provider_id)?;
        let (node, row) = self
            .locate(vmid)
            .await?
            .ok_or_else(|| ProvisionError::NotFound(format!("VM {vmid}")))?;
        if row["status"] == "stopped" {
            return Ok(noop());
        }
        let (verb, body) = match mode {
            StopMode::Graceful { timeout } => ("shutdown", json!({ "timeout": timeout.as_secs() })),
            StopMode::Force => ("stop", json!({})),
        };
        Ok(task(
            &self
                .api
                .post(&format!("/nodes/{node}/qemu/{vmid}/status/{verb}"), &body)
                .await?,
        ))
    }

    async fn snapshot(
        &self,
        m: &MachineRef,
        req: SnapshotRequest,
        idem: IdempotencyKey,
    ) -> ProvisionResult<Snapshot> {
        let vmid = vmid_of(&m.provider_id)?;
        let node = self.node_of(vmid).await?;
        let name = format!("s-{}", idem_label(&idem));
        match self
            .api
            .post(
                &format!("/nodes/{node}/qemu/{vmid}/snapshot"),
                &json!({ "snapname": name, "vmstate": 0, "description": req.description }),
            )
            .await
        {
            Ok(upid) => self.wait_upid(&upid, Duration::from_mins(30)).await?,
            Err(ProvisionError::InvalidRequest(m)) if m.contains("already used") => {}
            Err(e) => return Err(e),
        }
        Ok(Snapshot {
            r#ref: SnapshotRef {
                provider_id: format!("{vmid}@{name}"),
            },
            created_at: OffsetDateTime::now_utc(),
        })
    }

    async fn restore(&self, req: RestoreRequest, idem: IdempotencyKey) -> ProvisionResult<Machine> {
        match req {
            RestoreRequest::InPlace { machine, snapshot } => {
                let vmid = vmid_of(&machine.provider_id)?;
                let name = snapshot
                    .provider_id
                    .split_once('@')
                    .map_or(snapshot.provider_id.as_str(), |(_, n)| n)
                    .to_owned();
                let node = self.node_of(vmid).await?;
                let upid = self
                    .api
                    .post(
                        &format!(
                            "/nodes/{node}/qemu/{vmid}/snapshot/{}/rollback",
                            encode(&name)
                        ),
                        &json!({}),
                    )
                    .await?;
                self.wait_upid(&upid, Duration::from_mins(30)).await?;
                self.machine(vmid, &machine.machine_id).await
            }
            RestoreRequest::NewMachineFromSnapshot { snapshot, create } => {
                let mut create = *create;
                create.image = ImageRef {
                    version: create.image.version,
                    provider_image: snapshot.provider_id,
                };
                self.create(create, idem).await
            }
        }
    }

    async fn resize(
        &self,
        target: ResizeTarget,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        match target {
            ResizeTarget::Machine { machine, size } => {
                let vmid = vmid_of(&machine.provider_id)?;
                let node = self.node_of(vmid).await?;
                self.api
                    .put(
                        &format!("/nodes/{node}/qemu/{vmid}/config"),
                        &json!({ "cores": size.vcpu, "memory": u64::from(size.ram_gb) * 1024 }),
                    )
                    .await?;
                Ok(noop())
            }
            ResizeTarget::Volume { volume, size_gb } => {
                let vmid = vmid_of(&volume.provider_id)?;
                let disk = volume
                    .provider_id
                    .split_once(':')
                    .map_or("scsi1", |(_, d)| d)
                    .to_owned();
                let node = self.node_of(vmid).await?;
                self.api
                    .put(
                        &format!("/nodes/{node}/qemu/{vmid}/resize"),
                        &json!({ "disk": disk, "size": format!("{size_gb}G") }),
                    )
                    .await
                    .map_err(|e| match e {
                        ProvisionError::ProviderUnavailable(m) if m.contains("shrink") => {
                            ProvisionError::InvalidRequest("volumes only grow".into())
                        }
                        other => other,
                    })?;
                Ok(noop())
            }
        }
    }

    async fn destroy(
        &self,
        req: DestroyRequest,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<DestroyReceipt> {
        rules::destroy_preconditions(&req, &self.settings.env)?;
        let confirmed = match &req.target {
            DestroyTarget::Machine(m) => {
                let vmid = vmid_of(&m.provider_id)?;
                match self.owned_vm(vmid, &m.machine_id).await? {
                    None => true,
                    Some((node, row)) => {
                        self.api
                            .put(
                                &format!("/nodes/{node}/qemu/{vmid}/config"),
                                &json!({ "protection": 0 }),
                            )
                            .await?;
                        if row["status"] == "running" {
                            let upid = self
                                .api
                                .post(
                                    &format!("/nodes/{node}/qemu/{vmid}/status/stop"),
                                    &json!({}),
                                )
                                .await?;
                            self.wait_upid(&upid, self.timings.task).await?;
                        }
                        let upid = self
                            .api
                            .call(
                                Method::DELETE,
                                &format!(
                                    "/nodes/{node}/qemu/{vmid}?purge=1&destroy-unreferenced-disks=1"
                                ),
                                None,
                            )
                            .await?;
                        self.wait_upid(&upid, self.timings.delete).await?;
                        let deadline = tokio::time::Instant::now() + self.timings.delete;
                        loop {
                            if self.locate(vmid).await?.is_none() {
                                break true;
                            }
                            if tokio::time::Instant::now() >= deadline {
                                break false;
                            }
                            tokio::time::sleep(self.api.poll).await;
                        }
                    }
                }
            }
            DestroyTarget::Volume(v) => {
                let vmid = vmid_of(&v.provider_id)?;
                let disk = disk_key(&v.provider_id)?;
                match self.owned_vm(vmid, "").await? {
                    None => true,
                    Some((node, _)) => {
                        let path = format!("/nodes/{node}/qemu/{vmid}/config");
                        let config = self.api.get(&path).await?;
                        let volid = config[disk.as_str()]
                            .as_str()
                            .map(|d| d.split(',').next().unwrap_or_default().to_owned());
                        if let Some(volid) = volid {
                            // A protected VM keeps its disks: lift protection for the one change, then restore it.
                            self.api.put(&path, &json!({ "protection": 0 })).await?;
                            let removed = async {
                                self.api.put(&path, &json!({ "delete": disk })).await?;
                                if disk.starts_with("scsi") {
                                    // The detached drive becomes an `unusedN` with the same volume id: delete exactly that one.
                                    let after = self.api.get(&path).await?;
                                    let unused: Vec<String> = after
                                        .as_object()
                                        .map(|o| {
                                            o.iter()
                                                .filter(|(k, v)| {
                                                    k.starts_with("unused")
                                                        && v.as_str().is_some_and(|x| {
                                                            x.split(',').next()
                                                                == Some(volid.as_str())
                                                        })
                                                })
                                                .map(|(k, _)| k.clone())
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    for u in unused {
                                        self.api.put(&path, &json!({ "delete": u })).await?;
                                    }
                                }
                                Ok::<(), ProvisionError>(())
                            }
                            .await;
                            self.api.put(&path, &json!({ "protection": 1 })).await?;
                            removed?;
                        }
                        true
                    }
                }
            }
            DestroyTarget::Snapshot(snap) => {
                let (vm, name) = snap.provider_id.split_once('@').ok_or_else(|| {
                    ProvisionError::InvalidRequest("snapshot ids are <vmid>@<name>".into())
                })?;
                let vmid = vmid_of(vm)?;
                if !name.starts_with("s-")
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err(ProvisionError::protected(
                        "delete_protection",
                        "only snapshots this provisioner took (s-<idem>)",
                    ));
                }
                match self.owned_vm(vmid, "").await? {
                    None => true,
                    Some((node, _)) => {
                        match self
                            .api
                            .call(
                                Method::DELETE,
                                &format!("/nodes/{node}/qemu/{vmid}/snapshot/{}", encode(name)),
                                None,
                            )
                            .await
                        {
                            Ok(upid) => self.wait_upid(&upid, self.timings.task).await?,
                            Err(ProvisionError::NotFound(_)) => {}
                            Err(e) => return Err(e),
                        }
                        true
                    }
                }
            }
        };
        Ok(DestroyReceipt {
            target: req.target,
            provider_confirmed_absent: confirmed,
            checked_at: OffsetDateTime::now_utc(),
        })
    }

    async fn status(&self, m: &MachineRef) -> ProvisionResult<MachineStatus> {
        self.status_row(vmid_of(&m.provider_id)?).await
    }

    async fn attach_volume(
        &self,
        m: Option<&MachineRef>,
        op: VolumeAttach,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<VolumeAttachment> {
        let machine = m.ok_or_else(|| {
            ProvisionError::InvalidRequest("a Proxmox disk belongs to a VM".into())
        })?;
        let vmid = vmid_of(&machine.provider_id)?;
        let (node, _) = self
            .owned_vm(vmid, &machine.machine_id)
            .await?
            .ok_or_else(|| ProvisionError::NotFound(format!("VM {vmid}")))?;
        let path = format!("/nodes/{node}/qemu/{vmid}/config");
        let attached = |name: String, machine: Option<MachineRef>, slot: &str| VolumeAttachment {
            volume: VolumeRef {
                provider_id: format!("{vmid}:{slot}"),
                name,
            },
            device_hint: machine.as_ref().map(|_| "/dev/sdb".to_owned()),
            machine,
        };
        match op {
            VolumeAttach::CreateAndAttach { name, size_gb, .. } => {
                let config = self.api.get(&path).await?;
                if config.get("scsi1").is_none() {
                    let upid = self.api.post(&path, &json!({ "scsi1": format!("{}:{size_gb},discard=on,ssd=1", self.settings.storage) })).await?;
                    self.wait_upid(&upid, self.timings.task).await?;
                }
                Ok(attached(name, Some(machine.clone()), "scsi1"))
            }
            VolumeAttach::Attach(v) => {
                let disk = disk_key(&v.provider_id)?;
                if !disk.starts_with("unused") {
                    return Ok(attached(v.name, Some(machine.clone()), &disk));
                }
                let config = self.api.get(&path).await?;
                let volid = config[disk.as_str()]
                    .as_str()
                    .map(|s| s.split(',').next().unwrap_or_default().to_owned())
                    .ok_or_else(|| ProvisionError::NotFound(format!("disk {disk} of VM {vmid}")))?;
                if config.get("scsi1").is_some() {
                    return Err(ProvisionError::Conflict(format!(
                        "VM {vmid} already has a data disk"
                    )));
                }
                self.api
                    .put(&path, &json!({ "scsi1": volid, "delete": disk }))
                    .await?;
                Ok(attached(v.name, Some(machine.clone()), "scsi1"))
            }
            VolumeAttach::Detach(v) => {
                let disk = disk_key(&v.provider_id)?;
                if disk.starts_with("scsi") {
                    self.api.put(&path, &json!({ "delete": disk })).await?;
                }
                Ok(attached(v.name, None, "unused0"))
            }
            VolumeAttach::Move { volume, to } => {
                let target = vmid_of(&to.provider_id)?;
                self.owned_vm(target, &to.machine_id)
                    .await?
                    .ok_or_else(|| ProvisionError::NotFound(format!("VM {target}")))?;
                let disk = disk_key(&volume.provider_id)?;
                let upid = self
                    .api
                    .post(&format!("/nodes/{node}/qemu/{vmid}/move_disk"), &json!({ "disk": disk, "target-vmid": target, "target-disk": "scsi1", "delete": 1 }))
                    .await?;
                self.wait_upid(&upid, self.timings.task).await?;
                Ok(VolumeAttachment {
                    volume: VolumeRef {
                        provider_id: format!("{target}:scsi1"),
                        name: volume.name,
                    },
                    machine: Some(to),
                    device_hint: Some("/dev/sdb".into()),
                })
            }
        }
    }

    async fn isolate_network(
        &self,
        m: &MachineRef,
        mode: NetworkMode,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let vmid = vmid_of(&m.provider_id)?;
        let (node, _) = self
            .owned_vm(vmid, &m.machine_id)
            .await?
            .ok_or_else(|| ProvisionError::NotFound(format!("VM {vmid}")))?;
        match mode {
            NetworkMode::Quarantine => {}
            NetworkMode::Allowlisted(_) => self.firewall(&node, vmid, true).await?,
            // VM NIC firewall DROP in and out, no group (PS §3.1).
            NetworkMode::DenyAll => self.firewall(&node, vmid, false).await?,
        }
        Ok(noop())
    }

    async fn deliver_enrollment(
        &self,
        m: &MachineRef,
        e: EnrollmentDelivery,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let vmid = vmid_of(&m.provider_id)?;
        let (node, row) = self
            .locate(vmid)
            .await?
            .ok_or_else(|| ProvisionError::NotFound(format!("VM {vmid}")))?;
        if row["status"] != "running" {
            return Err(ProvisionError::Conflict(format!(
                "VM {vmid} is not running"
            )));
        }
        self.write_enroll(&node, vmid, &e.enroll_toml).await?;
        Ok(noop())
    }

    async fn wait(&self, handle: &OpHandle, timeout: Duration) -> ProvisionResult<OpOutcome> {
        if handle.provider_op_id == NOOP {
            return Ok(OpOutcome::Succeeded);
        }
        match self.api.wait_task(&handle.provider_op_id, timeout).await? {
            Ok(()) => Ok(OpOutcome::Succeeded),
            Err(exit) => Ok(OpOutcome::Failed {
                code: "task_failed".into(),
                message: exit,
            }),
        }
    }

    async fn resolve_image(&self, sel: &ImageSelector) -> ProvisionResult<ImageRef> {
        if sel.format != ImageFormat::ProxmoxTemplate {
            return Err(ProvisionError::InvalidRequest(format!(
                "Proxmox serves templates, not {:?}",
                sel.format
            )));
        }
        let (lo, hi) = range(&self.settings.templates_vmid_range)?;
        let wanted = match &sel.version {
            Some(v) => format!("img-{}", v.replace('.', "-")),
            None => format!("channel-{}", sel.channel),
        };
        let best = self
            .pool_members()
            .await?
            .into_iter()
            .filter(|m| m["template"] == 1)
            .filter(|m| {
                m["vmid"]
                    .as_u64()
                    .is_some_and(|v| (u64::from(lo)..=u64::from(hi)).contains(&v))
            })
            .filter(|m| {
                let t = tags_of(m);
                t.contains(&"ever-agent".to_owned())
                    && t.contains(&wanted)
                    && !t.contains(&"runtime-pending".to_owned())
            })
            .max_by_key(|m| m["vmid"].as_u64().unwrap_or_default())
            .ok_or_else(|| {
                ProvisionError::ImageNotFound(format!(
                    "{} {}",
                    sel.family,
                    sel.version.as_deref().unwrap_or(&sel.channel)
                ))
            })?;
        Ok(ImageRef {
            version: tags_of(&best)
                .iter()
                .find_map(|t| version_of_tag(t))
                .unwrap_or_default(),
            provider_image: best["vmid"].as_u64().unwrap_or_default().to_string(),
        })
    }

    async fn find_by_labels(&self, sel: &LabelSelector) -> ProvisionResult<Vec<ProviderResource>> {
        let mut out = Vec::new();
        for m in self
            .pool_members()
            .await?
            .into_iter()
            .filter(|m| m["template"] != 1)
        {
            let (Some(vmid), Some(node)) = (m["vmid"].as_u64(), m["node"].as_str()) else {
                continue;
            };
            let config = self
                .api
                .get(&format!("/nodes/{node}/qemu/{vmid}/config"))
                .await?;
            let labels = config["description"]
                .as_str()
                .and_then(parse_description)
                .unwrap_or_default();
            if matches(&labels, &sel.0) {
                out.push(ProviderResource {
                    kind: "vm".into(),
                    provider_id: vmid.to_string(),
                    labels,
                });
            }
        }
        Ok(out)
    }

    async fn capacity(
        &self,
        _placement: &Placement,
        size: &MachineSize,
    ) -> ProvisionResult<CapacityReport> {
        let nodes = self.api.get("/nodes").await?;
        let want = u64::from(size.ram_gb) * GB;
        let location_ok: Vec<String> = nodes
            .as_array()
            .into_iter()
            .flatten()
            .filter(|n| n["status"] == "online")
            .filter(|n| {
                n["maxmem"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(n["mem"].as_u64().unwrap_or(0))
                    >= want
            })
            .filter_map(|n| n["node"].as_str().map(str::to_owned))
            .filter(|n| {
                (self.settings.nodes.is_empty() || self.settings.nodes.contains(n))
                    && !self.settings.excluded_nodes.contains(n)
            })
            .collect();
        Ok(CapacityReport {
            size_available: !location_ok.is_empty(),
            location_ok,
            project_used: self.running_in_pool().await?,
            project_limit: self.settings.max_concurrent_vms,
        })
    }

    async fn verify(&self, target: &TargetConfig) -> ProvisionResult<VerifyReport> {
        let mut checks = Vec::new();
        let mut run =
            |check: &str, class: &str, required: bool, ok: bool, detail: String, since: Instant| {
                checks.push(VerifyCheck {
                    check: check.into(),
                    class: class.into(),
                    required,
                    ok,
                    detail,
                    duration_ms: u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX),
                });
            };
        let t = Instant::now();
        let reachable = self.api.get("/version").await;
        run(
            "api_reachable_pinned_tls",
            "reachability",
            true,
            reachable.is_ok(),
            reachable.as_ref().map_or_else(ToString::to_string, |v| {
                format!("Proxmox VE {}", v["version"].as_str().unwrap_or("?"))
            }),
            t,
        );
        let t = Instant::now();
        let pool = self.pool_members().await;
        run(
            "pool_usable",
            "permission_positive",
            true,
            pool.is_ok(),
            pool.as_ref().map_or_else(ToString::to_string, |m| {
                format!("pool {} lists {} members", self.settings.pool, m.len())
            }),
            t,
        );
        let t = Instant::now();
        let storage = self.api.get("/storage").await.map(|s| {
            s.as_array().is_some_and(|a| {
                a.iter()
                    .any(|x| x["storage"] == self.settings.storage.as_str())
            })
        });
        run(
            "storage_usable",
            "permission_positive",
            true,
            matches!(storage, Ok(true)),
            format!("storage {}", self.settings.storage),
            t,
        );
        let t = Instant::now();
        let vnet = self.api.get("/cluster/sdn/vnets").await.map(|s| {
            s.as_array().is_some_and(|a| {
                a.iter().any(|x| {
                    x["vnet"] == self.settings.vnet.as_str()
                        && x["zone"] == self.settings.sdn_zone.as_str()
                })
            })
        });
        run(
            "sdn_zone_and_vnet",
            "capability",
            true,
            matches!(vnet, Ok(true)),
            format!(
                "zone {} / vnet {}",
                self.settings.sdn_zone, self.settings.vnet
            ),
            t,
        );
        let t = Instant::now();
        let group = self.api.get("/cluster/firewall/groups").await.map(|s| {
            s.as_array().is_some_and(|a| {
                a.iter()
                    .any(|x| x["group"] == self.settings.security_group.as_str())
            })
        });
        run(
            "security_group",
            "capability",
            true,
            matches!(group, Ok(true)),
            format!("group {}", self.settings.security_group),
            t,
        );
        let t = Instant::now();
        let probe = self.settings.negative_probe_vmid;
        let outside = self
            .api
            .get(&format!("/nodes/node1/qemu/{probe}/config"))
            .await;
        run(
            "vm_outside_the_pool_is_refused",
            "permission_negative",
            true,
            matches!(outside, Err(ProvisionError::Unauthorized)),
            format!(
                "GET VM {probe} config → {}",
                outside
                    .as_ref()
                    .map_or_else(|e| e.http().code.to_owned(), |_| "readable".to_owned())
            ),
            t,
        );
        let t = Instant::now();
        let dc = self.api.get("/cluster/firewall/options").await;
        run(
            "datacenter_firewall_enabled",
            "isolation",
            true,
            matches!(&dc, Ok(o) if o["enable"] == 1),
            "every VM firewall needs the datacenter firewall on".into(),
            t,
        );
        // AT-10 needs a probe VM on the VNet: run acceptance.sh --at10 on the approved pool (spec 015 §2.10 #8).
        run(
            "at10_no_host_network_reachability",
            "isolation",
            true,
            false,
            "not run: AT-10 runs from acceptance.sh --at10 on a VM of this pool".into(),
            Instant::now(),
        );
        let ok = checks.iter().all(|c| c.ok || !c.required);
        Ok(VerifyReport {
            target_id: target.target_id.clone(),
            backend: "proxmox".into(),
            verified_at: OffsetDateTime::now_utc(),
            ok,
            checks,
            isolation_modes: vec![Isolation::Vm],
            credential_scope: "minimal".into(),
            locations_observed: vec!["homelab".into()],
            residency_ok: true,
            next_verify_at: Some(OffsetDateTime::now_utc() + time::Duration::days(1)),
        })
    }

    async fn price(
        &self,
        size: &MachineSize,
        _placement: &Placement,
        _isolation: Isolation,
    ) -> ProvisionResult<PriceQuote> {
        let tenant_paid = self
            .settings
            .cost_model
            .as_ref()
            .is_some_and(|c| c.kind == "tenant_paid");
        let (running, disk) = match (tenant_paid, self.rate_card()) {
            (true, _) => (Decimal::ZERO, Decimal::ZERO),
            (false, Some(card)) => (
                card.eur_per_vcpu_hour * Decimal::from(size.vcpu)
                    + card.eur_per_gb_ram_hour * Decimal::from(size.ram_gb),
                card.eur_per_gb_disk_month,
            ),
            (false, None) => {
                return Err(ProvisionError::InvalidRequest(format!(
                    "target {} has no rate card",
                    self.target_id
                )));
            }
        };
        Ok(PriceQuote {
            eur_per_hour_running: running,
            // A stopped Proxmox VM holds only its disk.
            eur_per_hour_stopped: Decimal::ZERO,
            eur_per_gb_month_volume: disk,
            eur_per_month_ipv4: Decimal::ZERO,
            basis: if tenant_paid {
                CostBasis::TenantPaid
            } else {
                CostBasis::RateCard
            },
            price_ref: format!("rate_card:{}", self.target_id),
            valid_at: OffsetDateTime::now_utc(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{range, version_of_tag};

    #[test]
    fn ranges_and_image_tags_parse() {
        assert_eq!(range("7000-7999").unwrap(), (7000, 7999));
        assert!(range("7999-7000").is_err());
        assert!(range("abc").is_err());
        assert_eq!(version_of_tag("img-2026-10").as_deref(), Some("2026.10"));
        assert_eq!(
            version_of_tag("img-2026-10-1").as_deref(),
            Some("2026.10.1")
        );
        assert_eq!(version_of_tag("channel-stable"), None);
    }
}
