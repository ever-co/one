//! The Hetzner Cloud backend of one target (provisioning spec §3.5): every trait method that has a
//! Hetzner API (spec 015 decision 10).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_provisioner_api::labels::{idem_label, key, selector, sub_key};
use ever_one_provisioner_api::{
    CapacityReport, CostBasis, CreateMachine, DestroyReceipt, DestroyRequest, DestroyTarget,
    IdempotencyKey, ImageFormat, ImageRef, ImageSelector, Isolation, LabelSelector, Labels,
    Machine, MachineRef, MachineSize, MachineState, MachineStatus, NetworkMode, OpHandle,
    OpOutcome, Placement, PriceQuote, ProviderKind, ProviderResource, ProvisionError,
    ProvisionResult, Provisioner, ResizeTarget, RestoreRequest, SizeClass, Snapshot, SnapshotKind,
    SnapshotRef, SnapshotRequest, StopMode, TargetConfig, VerifyCheck, VerifyReport, VolumeAttach,
    VolumeAttachment, VolumeRef, rules,
};
use reqwest::Method;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::api::Api;

/// The settings of one Hetzner target (`TargetSpec.config`, PS §2C / §3.5); unknown keys are ignored
/// because the provisioner adds the target's `locations` and `cost_model`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TargetSettings {
    /// The API base.
    pub api_url: String,
    /// The environment variable that holds the project token (the operator's grant).
    pub token_env: String,
    /// The default firewall (PS §3.5).
    pub firewall_name: String,
    /// The deny-all firewall of `isolate_network(DenyAll)` (PS §3.1).
    pub denyall_firewall_name: String,
    /// The sentinel key so Hetzner never mails a root password (PS §3.5).
    pub sentinel_ssh_key: String,
    /// A public IPv4 (github.com has no IPv6).
    pub enable_ipv4: bool,
    /// A public IPv6.
    pub enable_ipv6: bool,
    /// The project's server limit (the API does not expose it).
    pub project_server_limit: u32,
    /// Size class → server type (PS §9.1 `SIZE_MAP`).
    pub size_map: BTreeMap<String, String>,
    /// `prod`, `stage` or `dev` (labels, approval rules).
    pub env: String,
    /// The locations this target places in, in fallback order.
    pub locations: Vec<String>,
    /// The resolvers DNS may reach through the firewall (PS §3.5; verify the addresses).
    pub dns_resolvers: Vec<String>,
}

impl Default for TargetSettings {
    fn default() -> Self {
        Self {
            api_url: "https://api.hetzner.cloud/v1".to_owned(),
            token_env: crate::DEFAULT_TOKEN_ENV.to_owned(),
            firewall_name: "ever-agent-default".to_owned(),
            denyall_firewall_name: "ever-agent-denyall".to_owned(),
            sentinel_ssh_key: "ever-agent-nologin".to_owned(),
            enable_ipv4: true,
            enable_ipv6: true,
            project_server_limit: 50,
            size_map: BTreeMap::from([
                ("small".to_owned(), "cx22".to_owned()),
                ("standard".to_owned(), "cpx31".to_owned()),
                ("heavy".to_owned(), "ccx23".to_owned()),
                ("xheavy".to_owned(), "ccx33".to_owned()),
            ]),
            // Fail closed: a target that does not say it is dev or stage gets prod's approval rule.
            env: "prod".to_owned(),
            locations: Vec::new(),
            dns_resolvers: vec![
                "185.12.64.1/32".to_owned(),
                "185.12.64.2/32".to_owned(),
                "2a01:4ff:ff00::add:1/128".to_owned(),
                "2a01:4ff:ff00::add:2/128".to_owned(),
            ],
        }
    }
}

/// Timings of the backend.
#[derive(Debug, Clone, Copy)]
pub struct Timings {
    /// An action's limit (create, power).
    pub action: Duration,
    /// A delete's limit (PS §3.2: 5 min).
    pub delete: Duration,
}

#[derive(Debug, Clone)]
struct Baseline {
    ssh_key: String,
}

/// `one.ever.co/network` while the default firewall applies.
const NET_ALLOWLISTED: &str = "allowlisted";
/// `one.ever.co/network` while the deny-all firewall applies (`isolate_network(DenyAll)`).
const NET_DENYALL: &str = "denyall";
/// The `managed-by` value of everything this backend creates.
const MANAGED_BY: &str = "ever-one-provisioner";

fn strip(id: &str) -> &str {
    id.split_once('_').map_or(id, |(_, rest)| rest)
}

/// Refuses to touch a resource this provisioner did not create: the
/// `managed-by` label, the role, and for machines the machine id must match.
fn owned(resource: &Value, roles: &[&str], machine_id: Option<&str>) -> ProvisionResult<()> {
    let labels = labels_of(&resource["labels"]);
    let ok = labels.get(&key("managed-by")).map(String::as_str) == Some(MANAGED_BY)
        && labels
            .get(&key("role"))
            .is_some_and(|r| roles.contains(&r.as_str()))
        && machine_id.is_none_or(|m| {
            m.is_empty() || labels.get(&key("machine")).map(String::as_str) == Some(strip(m))
        });
    if ok {
        Ok(())
    } else {
        Err(ProvisionError::protected(
            "delete_protection",
            "the resource is not one this provisioner created for that machine",
        ))
    }
}

/// One Hetzner target.
pub struct HetznerBackend {
    api: Api,
    target_id: String,
    settings: TargetSettings,
    timings: Timings,
    baseline: tokio::sync::OnceCell<Baseline>,
    pricing: Mutex<Option<(Instant, Value)>>,
}

impl std::fmt::Debug for HetznerBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HetznerBackend")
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

fn op(action: &Value) -> OpHandle {
    OpHandle {
        provider_op_id: action["id"]
            .as_u64()
            .map_or_else(|| NOOP.to_owned(), |i| i.to_string()),
        node: None,
        started_at: OffsetDateTime::now_utc(),
    }
}

fn labels_of(v: &Value) -> Labels {
    v.as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn state_of(status: &str) -> MachineState {
    match status {
        "initializing" => MachineState::Creating,
        "starting" => MachineState::Starting,
        "running" => MachineState::Running,
        "stopping" => MachineState::Stopping,
        "off" => MachineState::Off,
        "deleting" => MachineState::Deleting,
        "rebuilding" => MachineState::Rebuilding,
        "migrating" => MachineState::Migrating,
        _ => MachineState::Unknown,
    }
}

fn status_of(server: &Value) -> MachineStatus {
    MachineStatus {
        state: state_of(server["status"].as_str().unwrap_or_default()),
        location: server["datacenter"]["location"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        size_name: server["server_type"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        image_id: server["image"]["id"]
            .as_u64()
            .map(|i| i.to_string())
            .unwrap_or_default(),
        protection: server["protection"]["delete"].as_bool().unwrap_or(false),
        volumes: server["volumes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_u64)
                    .map(|id| VolumeRef {
                        provider_id: id.to_string(),
                        name: String::new(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        provider_raw: server["status"].as_str().unwrap_or_default().to_owned(),
    }
}

fn ip(v: &Value) -> Option<IpAddr> {
    v["ip"].as_str()?.split('/').next()?.parse().ok()
}

fn machine_of(server: &Value, machine_id: &str) -> Machine {
    let labels = labels_of(&server["labels"]);
    Machine {
        r#ref: MachineRef {
            provider: ProviderKind::Hetzner,
            provider_id: server["id"]
                .as_u64()
                .map(|i| i.to_string())
                .unwrap_or_default(),
            machine_id: machine_id.to_owned(),
        },
        status: status_of(server),
        ipv4: ip(&server["public_net"]["ipv4"]),
        ipv6: ip(&server["public_net"]["ipv6"]),
        created_at: server["created"]
            .as_str()
            .and_then(|c| {
                OffsetDateTime::parse(c, &time::format_description::well_known::Rfc3339).ok()
            })
            .unwrap_or_else(OffsetDateTime::now_utc),
        labels,
    }
}

fn id_of(provider_id: &str) -> ProvisionResult<u64> {
    provider_id
        .parse()
        .map_err(|_| ProvisionError::InvalidRequest(format!("`{provider_id}` is not a Hetzner id")))
}

const fn class_key(class: SizeClass) -> &'static str {
    match class {
        SizeClass::Small => "small",
        SizeClass::Standard => "standard",
        SizeClass::Heavy => "heavy",
        SizeClass::XHeavy => "xheavy",
    }
}

/// An OpenSSH Ed25519 public key whose private half is dropped at once (PS §3.5 sentinel).
fn sentinel_public_key() -> ProvisionResult<String> {
    use ring::signature::KeyPair as _;
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| ProvisionError::Internal("key generation".into()))?;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| ProvisionError::Internal("key generation".into()))?;
    let mut blob = Vec::new();
    for part in [b"ssh-ed25519".as_slice(), pair.public_key().as_ref()] {
        blob.extend_from_slice(&u32::try_from(part.len()).unwrap_or_default().to_be_bytes());
        blob.extend_from_slice(part);
    }
    Ok(format!(
        "ssh-ed25519 {} ever-agent-nologin",
        base64::engine::general_purpose::STANDARD.encode(blob)
    ))
}

impl HetznerBackend {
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
            baseline: tokio::sync::OnceCell::new(),
            pricing: Mutex::new(None),
        }
    }

    fn server_type(&self, class: SizeClass) -> ProvisionResult<String> {
        self.settings
            .size_map
            .get(class_key(class))
            .cloned()
            .ok_or_else(|| {
                ProvisionError::InvalidRequest(format!("no server type for size {class:?}"))
            })
    }

    fn default_rules(&self) -> Value {
        let any = json!(["0.0.0.0/0", "::/0"]);
        let rule = |protocol: &str, port: Option<&str>, dest: &Value, why: &str| {
            let mut r = json!({ "direction": "out", "protocol": protocol, "destination_ips": dest, "description": why });
            if let Some(p) = port {
                r["port"] = json!(p);
            }
            r
        };
        let dns = json!(self.settings.dns_resolvers);
        json!([
            rule(
                "tcp",
                Some("443"),
                &any,
                "HTTPS (allowlisted names, Tailscale control/DERP)"
            ),
            rule("tcp", Some("80"), &any, "apt mirrors (filtered on the VM)"),
            rule("udp", Some("41641"), &any, "WireGuard direct paths"),
            rule("udp", Some("3478"), &any, "STUN"),
            rule(
                "udp",
                Some("53"),
                &dns,
                "DNS to the provider resolvers only"
            ),
            rule(
                "tcp",
                Some("53"),
                &dns,
                "DNS to the provider resolvers only"
            ),
            rule("udp", Some("123"), &any, "NTP"),
            rule("icmp", None, &any, "PMTU"),
        ])
    }

    /// The deny-all firewall's rules. Hetzner allows all outbound traffic when a firewall has no
    /// outbound rule, so it carries one rule to TEST-NET-1:9 and therefore denies everything else.
    fn denyall_rules() -> Value {
        json!([{ "direction": "out", "protocol": "tcp", "port": "9", "destination_ips": ["192.0.2.1/32"],
                 "description": "deny-all marker (isolate_network DenyAll, PS §3.1)" }])
    }

    /// The default firewall's selector: agent instances whose network label says `allowlisted`
    /// (set at create; an explicit value, not a `!=` that depends on how absent labels match).
    fn default_selector() -> String {
        format!(
            "{}=agent-instance,{}={NET_ALLOWLISTED}",
            key("role"),
            key("network")
        )
    }

    fn denyall_selector() -> String {
        format!("{}={NET_DENYALL}", key("network"))
    }

    /// The firewalls (reconciled to their rules and selector) and the sentinel key, once per process;
    /// never deleted (PS §3.5 "created/verified when the provisioner starts").
    async fn baseline(&self) -> ProvisionResult<&Baseline> {
        self.baseline
            .get_or_try_init(|| async {
                self.ensure_firewall(&self.settings.firewall_name, self.default_rules(), &Self::default_selector())
                    .await?;
                self.ensure_firewall(&self.settings.denyall_firewall_name, Self::denyall_rules(), &Self::denyall_selector())
                    .await?;
                let name = self.settings.sentinel_ssh_key.clone();
                let keys = self.api.list("/ssh_keys", "ssh_keys", &[("name", name.clone())]).await?;
                if keys.is_empty() {
                    let body = json!({ "name": name, "public_key": sentinel_public_key()?,
                                       "labels": { key("managed-by"): "ever-one-provisioner", key("role"): "sentinel-key" } });
                    match self.api.post("/ssh_keys", &body).await {
                        Ok(_) | Err(ProvisionError::InvalidRequest(_)) => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(Baseline { ssh_key: name })
            })
            .await
    }

    /// Finds or creates a firewall and makes an existing one match: its rules and exactly our
    /// selector (a firewall created by hand with other rules — or none, which allows all outbound —
    /// must never be trusted as is).
    async fn ensure_firewall(
        &self,
        name: &str,
        rules: Value,
        selector: &str,
    ) -> ProvisionResult<u64> {
        let found = self
            .api
            .list("/firewalls", "firewalls", &[("name", name.to_owned())])
            .await?;
        if let Some(fw) = found.first() {
            let id = fw["id"]
                .as_u64()
                .ok_or_else(|| ProvisionError::Internal(format!("firewall {name} without id")))?;
            let want_target =
                json!({ "type": "label_selector", "label_selector": { "selector": selector } });
            let same_rules = fw["rules"].as_array().is_some_and(|have| {
                let norm = |r: &Value| {
                    json!([
                        r["direction"],
                        r["protocol"],
                        r["port"],
                        r["destination_ips"]
                    ])
                };
                let want: Vec<Value> = rules
                    .as_array()
                    .map(|a| a.iter().map(norm).collect())
                    .unwrap_or_default();
                have.iter().map(norm).collect::<Vec<_>>() == want
            });
            if !same_rules {
                tracing::warn!(
                    firewall = name,
                    "provisioner-hetzner: firewall rules drifted; resetting them"
                );
                let a = self
                    .api
                    .post(
                        &format!("/firewalls/{id}/actions/set_rules"),
                        &json!({ "rules": rules }),
                    )
                    .await?;
                self.wait_actions(&a).await?;
            }
            let applied = fw["applied_to"].as_array().cloned().unwrap_or_default();
            let stray: Vec<Value> = applied
                .iter()
                .filter(|t| {
                    t["type"] != "label_selector" || t["label_selector"]["selector"] != selector
                })
                .cloned()
                .collect();
            if !stray.is_empty() {
                tracing::warn!(
                    firewall = name,
                    "provisioner-hetzner: firewall applied elsewhere; detaching"
                );
                let a = self
                    .api
                    .post(
                        &format!("/firewalls/{id}/actions/remove_from_resources"),
                        &json!({ "remove_from": stray }),
                    )
                    .await?;
                self.wait_actions(&a).await?;
            }
            if !applied.iter().any(|t| {
                t["type"] == "label_selector" && t["label_selector"]["selector"] == selector
            }) {
                let a = self
                    .api
                    .post(
                        &format!("/firewalls/{id}/actions/apply_to_resources"),
                        &json!({ "apply_to": [want_target] }),
                    )
                    .await?;
                self.wait_actions(&a).await?;
            }
            return Ok(id);
        }
        let body = json!({ "name": name, "rules": rules,
            "labels": { key("managed-by"): "ever-one-provisioner", key("role"): "agent-firewall" },
            "apply_to": [{ "type": "label_selector", "label_selector": { "selector": selector } }] });
        match self.api.post("/firewalls", &body).await {
            Ok(v) => v["firewall"]["id"]
                .as_u64()
                .ok_or_else(|| ProvisionError::Internal("firewall without id".into())),
            Err(ProvisionError::InvalidRequest(_)) => {
                // Another process created it meanwhile (uniqueness_error).
                let found = self
                    .api
                    .list("/firewalls", "firewalls", &[("name", name.to_owned())])
                    .await?;
                found
                    .first()
                    .and_then(|f| f["id"].as_u64())
                    .ok_or_else(|| ProvisionError::Internal(format!("firewall {name}")))
            }
            Err(e) => Err(e),
        }
    }

    async fn find_one(
        &self,
        path: &str,
        key_name: &str,
        labels: &Labels,
    ) -> ProvisionResult<Option<Value>> {
        let items = self
            .api
            .list(path, key_name, &[("label_selector", selector(labels))])
            .await?;
        Ok(items.into_iter().next())
    }

    async fn wait_actions(&self, body: &Value) -> ProvisionResult<()> {
        for a in body["actions"].as_array().into_iter().flatten() {
            self.wait_handle(a, self.timings.action).await?;
        }
        if body.get("action").is_some() {
            self.wait_handle(&body["action"], self.timings.action)
                .await?;
        }
        Ok(())
    }

    async fn wait_handle(&self, action: &Value, limit: Duration) -> ProvisionResult<()> {
        match action["id"].as_u64() {
            Some(id) => self.api.wait_action(id, limit).await,
            None => Ok(()),
        }
    }

    async fn server(&self, id: u64) -> ProvisionResult<Value> {
        Ok(self.api.get(&format!("/servers/{id}")).await?["server"].clone())
    }

    /// A server an earlier attempt of the same key created: it must be this machine's (else the key was
    /// reused for another request) and it gets the protection the earlier attempt may not have set.
    async fn adopt(&self, server: &Value, req: &CreateMachine) -> ProvisionResult<Machine> {
        let labels = labels_of(&server["labels"]);
        if labels.get(&key("machine")) != req.labels.get(&key("machine")) {
            return Err(ProvisionError::IdempotencyMismatch(format!(
                "the idempotency label belongs to another machine than {}",
                req.machine_id
            )));
        }
        let id = server["id"]
            .as_u64()
            .ok_or_else(|| ProvisionError::Internal("server without id".into()))?;
        if server["protection"]["delete"] != true || server["protection"]["rebuild"] != true {
            let p = self
                .api
                .post(
                    &format!("/servers/{id}/actions/change_protection"),
                    &json!({ "delete": true, "rebuild": true }),
                )
                .await?;
            self.wait_handle(&p["action"], self.timings.action).await?;
        }
        Ok(machine_of(&self.server(id).await?, &req.machine_id))
    }

    /// Locations of `placement` (or the target's) where `server_type` is available now.
    async fn available_locations(
        &self,
        placement: &Placement,
        server_type: &str,
    ) -> ProvisionResult<Vec<String>> {
        let types = self.api.get("/server_types").await?;
        let type_id = types["server_types"]
            .as_array()
            .and_then(|a| a.iter().find(|t| t["name"] == server_type))
            .and_then(|t| t["id"].as_u64())
            .ok_or_else(|| {
                ProvisionError::InvalidRequest(format!("server type {server_type} does not exist"))
            })?;
        let dcs = self.api.get("/datacenters").await?;
        let wanted: Vec<String> = if placement.locations.is_empty() {
            self.settings.locations.clone()
        } else {
            placement.locations.clone()
        };
        let mut ok = Vec::new();
        for loc in &wanted {
            let available = dcs["datacenters"].as_array().is_some_and(|a| {
                a.iter().any(|d| {
                    d["location"]["name"] == loc.as_str()
                        && d["server_types"]["available"]
                            .as_array()
                            .is_some_and(|t| t.iter().any(|x| x.as_u64() == Some(type_id)))
                })
            });
            if available {
                ok.push(loc.clone());
            }
        }
        Ok(ok)
    }

    async fn placement_group(&self, name: &str, labels: &Labels) -> ProvisionResult<u64> {
        for n in 1..=20_u32 {
            let candidate = if n == 1 {
                name.to_owned()
            } else {
                format!("{name}-{n}")
            };
            let found = self
                .api
                .list(
                    "/placement_groups",
                    "placement_groups",
                    &[("name", candidate.clone())],
                )
                .await?;
            if let Some(g) = found.first() {
                if g["servers"].as_array().map_or(0, Vec::len) < 10 {
                    return g["id"]
                        .as_u64()
                        .ok_or_else(|| ProvisionError::Internal("placement group".into()));
                }
                continue;
            }
            let body = json!({ "name": candidate, "type": "spread", "labels": labels });
            match self.api.post("/placement_groups", &body).await {
                Ok(v) => {
                    return v["placement_group"]["id"].as_u64().ok_or_else(|| {
                        ProvisionError::Internal("placement group without id".into())
                    });
                }
                // Another machine of the same tenant and client created it between the list and
                // the create (machines of one spread group are provisioned concurrently): use it,
                // as the firewall does. Only a full one sends this machine to the next name.
                Err(ProvisionError::InvalidRequest(m)) if m.starts_with("uniqueness_error") => {
                    let raced = self
                        .api
                        .list(
                            "/placement_groups",
                            "placement_groups",
                            &[("name", candidate.clone())],
                        )
                        .await?;
                    if let Some(g) = raced.first()
                        && g["servers"].as_array().map_or(0, Vec::len) < 10
                    {
                        return g["id"]
                            .as_u64()
                            .ok_or_else(|| ProvisionError::Internal("placement group".into()));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(ProvisionError::CapacityUnavailable {
            location: String::new(),
            size: format!("placement group {name}"),
        })
    }

    async fn data_volume(
        &self,
        req: &CreateMachine,
        idem: &IdempotencyKey,
        location: &str,
    ) -> ProvisionResult<Option<u64>> {
        let Some(dv) = &req.data_volume else {
            return Ok(None);
        };
        let vkey = sub_key(idem, "volume");
        let mut labels = dv.labels.clone();
        labels.insert(key("idem"), idem_label(&vkey));
        if let Some(v) = self
            .find_one(
                "/volumes",
                "volumes",
                &BTreeMap::from([(key("idem"), idem_label(&vkey))]),
            )
            .await?
        {
            return Ok(v["id"].as_u64());
        }
        let body = json!({ "name": dv.name, "size": dv.size_gb, "location": location, "labels": labels,
                           "format": Value::Null, "automount": false });
        let created = self.api.post("/volumes", &body).await?;
        self.wait_handle(&created["action"], self.timings.action)
            .await?;
        let id = created["volume"]["id"]
            .as_u64()
            .ok_or_else(|| ProvisionError::Internal("volume without id".into()))?;
        let protect = self
            .api
            .post(
                &format!("/volumes/{id}/actions/change_protection"),
                &json!({ "delete": true }),
            )
            .await?;
        self.wait_handle(&protect["action"], self.timings.action)
            .await?;
        Ok(Some(id))
    }

    async fn drop_volume(&self, id: u64) {
        let _ = self
            .api
            .post(
                &format!("/volumes/{id}/actions/change_protection"),
                &json!({ "delete": false }),
            )
            .await;
        let _ = self
            .api
            .call(Method::DELETE, &format!("/volumes/{id}"), None)
            .await;
    }

    async fn gone(&self, path: &str) -> ProvisionResult<bool> {
        let deadline = tokio::time::Instant::now() + self.timings.delete;
        loop {
            match self.api.get(path).await {
                Err(ProvisionError::NotFound(_)) => return Ok(true),
                Err(e) => return Err(e),
                Ok(_) if tokio::time::Instant::now() >= deadline => return Ok(false),
                Ok(_) => tokio::time::sleep(self.api.poll).await,
            }
        }
    }

    async fn pricing(&self) -> ProvisionResult<Value> {
        if let Ok(guard) = self.pricing.lock()
            && let Some((at, v)) = guard.as_ref()
            && at.elapsed() < Duration::from_secs(3600)
        {
            return Ok(v.clone());
        }
        let v = self.api.get("/pricing").await?;
        if let Ok(mut guard) = self.pricing.lock() {
            *guard = Some((Instant::now(), v.clone()));
        }
        Ok(v)
    }
}

fn dec(v: &Value) -> Decimal {
    v.as_str().and_then(|s| s.parse().ok()).unwrap_or_default()
}

#[async_trait]
impl Provisioner for HetznerBackend {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Hetzner
    }

    async fn create(&self, req: CreateMachine, idem: IdempotencyKey) -> ProvisionResult<Machine> {
        let idem_value = idem_label(&idem);
        let by_idem = BTreeMap::from([(key("idem"), idem_value.clone())]);
        if let Some(existing) = self.find_one("/servers", "servers", &by_idem).await? {
            return self.adopt(&existing, &req).await;
        }
        let baseline = self.baseline().await?.clone();
        let server_type = self.server_type(req.size.class)?;
        let locations = self
            .available_locations(&req.placement, &server_type)
            .await?;
        if locations.is_empty() {
            return Err(ProvisionError::CapacityUnavailable {
                location: req.placement.locations.join(","),
                size: server_type,
            });
        }
        let pg = match &req.placement.spread_group {
            Some(name) => Some(
                self.placement_group(
                    name,
                    &BTreeMap::from([
                        (key("managed-by"), "ever-one-provisioner".to_owned()),
                        (key("role"), "agent-placement".to_owned()),
                    ]),
                )
                .await?,
            ),
            None => None,
        };
        let mut labels = req.labels.clone();
        labels.insert(key("idem"), idem_value);
        labels.insert(key("network"), NET_ALLOWLISTED.to_owned());
        let image: Value = req
            .image
            .provider_image
            .parse::<u64>()
            .map_or_else(|_| json!(req.image.provider_image), |i| json!(i));
        let mut last = None;
        for location in locations {
            let volume = self.data_volume(&req, &idem, &location).await?;
            let mut volumes: Vec<Value> = req
                .volumes
                .iter()
                .filter_map(|v| v.provider_id.parse::<u64>().ok())
                .map(|v| json!(v))
                .collect();
            if let Some(v) = volume {
                volumes.push(json!(v));
            }
            let mut body = json!({
                "name": req.hostname, "server_type": server_type, "image": image, "location": location,
                "labels": labels, "user_data": req.user_data.0, "ssh_keys": [baseline.ssh_key],
                "public_net": { "enable_ipv4": self.settings.enable_ipv4, "enable_ipv6": self.settings.enable_ipv6 },
                "volumes": volumes, "automount": false, "start_after_create": req.start });
            if let Some(pg) = pg {
                body["placement_group"] = json!(pg);
            }
            match self.api.post("/servers", &body).await {
                Ok(created) => {
                    self.wait_handle(&created["action"], self.timings.action)
                        .await?;
                    let id = created["server"]["id"]
                        .as_u64()
                        .ok_or_else(|| ProvisionError::Internal("server without id".into()))?;
                    let protect = self
                        .api
                        .post(
                            &format!("/servers/{id}/actions/change_protection"),
                            &json!({ "delete": true, "rebuild": true }),
                        )
                        .await?;
                    self.wait_handle(&protect["action"], self.timings.action)
                        .await?;
                    return Ok(machine_of(&self.server(id).await?, &req.machine_id));
                }
                Err(ProvisionError::InvalidRequest(m)) if m.starts_with("uniqueness_error") => {
                    // A retry raced its own earlier call: the idem label decides (PS §3.4).
                    if let Some(existing) = self.find_one("/servers", "servers", &by_idem).await? {
                        return self.adopt(&existing, &req).await;
                    }
                    return Err(ProvisionError::InvalidRequest(format!(
                        "the server name {} is taken by another machine",
                        req.hostname
                    )));
                }
                Err(e @ ProvisionError::CapacityUnavailable { .. }) => {
                    if let Some(v) = volume {
                        self.drop_volume(v).await;
                    }
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or(ProvisionError::CapacityUnavailable {
            location: String::new(),
            size: server_type,
        }))
    }

    async fn start(&self, m: &MachineRef, _idem: IdempotencyKey) -> ProvisionResult<OpHandle> {
        let id = id_of(&m.provider_id)?;
        if self.server(id).await?["status"] == "running" {
            return Ok(noop());
        }
        Ok(op(&self
            .api
            .post(&format!("/servers/{id}/actions/poweron"), &json!({}))
            .await?["action"]))
    }

    async fn stop(
        &self,
        m: &MachineRef,
        mode: StopMode,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let id = id_of(&m.provider_id)?;
        if self.server(id).await?["status"] == "off" {
            return Ok(noop());
        }
        let verb = match mode {
            StopMode::Graceful { .. } => "shutdown",
            StopMode::Force => "poweroff",
        };
        Ok(op(&self
            .api
            .post(&format!("/servers/{id}/actions/{verb}"), &json!({}))
            .await?["action"]))
    }

    async fn snapshot(
        &self,
        m: &MachineRef,
        req: SnapshotRequest,
        idem: IdempotencyKey,
    ) -> ProvisionResult<Snapshot> {
        let id = id_of(&m.provider_id)?;
        let mut labels = req.labels.clone();
        labels.insert(key("idem"), idem_label(&idem));
        labels.insert(key("managed-by"), MANAGED_BY.to_owned());
        labels.insert(key("machine"), strip(&m.machine_id).to_owned());
        labels.insert(
            key("role"),
            match req.kind {
                SnapshotKind::Root => "agent-root-snapshot".to_owned(),
                SnapshotKind::Forensic => "agent-forensic".to_owned(),
            },
        );
        let by_idem = BTreeMap::from([(key("idem"), idem_label(&idem))]);
        let existing = self
            .api
            .list(
                "/images",
                "images",
                &[
                    ("type", "snapshot".to_owned()),
                    ("label_selector", selector(&by_idem)),
                ],
            )
            .await?;
        let image = if let Some(i) = existing.into_iter().next() {
            i
        } else {
            let created = self.api.post(&format!("/servers/{id}/actions/create_image"),
                &json!({ "type": "snapshot", "description": req.description, "labels": labels })).await?;
            self.wait_handle(&created["action"], Duration::from_mins(30))
                .await?;
            created["image"].clone()
        };
        Ok(Snapshot {
            r#ref: SnapshotRef {
                provider_id: image["id"]
                    .as_u64()
                    .map(|i| i.to_string())
                    .unwrap_or_default(),
            },
            created_at: OffsetDateTime::now_utc(),
        })
    }

    async fn restore(&self, req: RestoreRequest, idem: IdempotencyKey) -> ProvisionResult<Machine> {
        match req {
            RestoreRequest::NewMachineFromSnapshot { snapshot, create } => {
                let mut create = *create;
                create.image = ImageRef {
                    version: create.image.version,
                    provider_image: snapshot.provider_id,
                };
                self.create(create, idem).await
            }
            RestoreRequest::InPlace { .. } => Err(ProvisionError::Unsupported(
                "an in-place restore (Hetzner has no rollback; PS §3.2)".into(),
            )),
        }
    }

    async fn resize(
        &self,
        target: ResizeTarget,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        match target {
            ResizeTarget::Machine { machine, size } => {
                let id = id_of(&machine.provider_id)?;
                let server = self.server(id).await?;
                let want = self.server_type(size.class)?;
                if server["server_type"]["name"] == want.as_str() {
                    return Ok(noop());
                }
                if server["status"] != "off" {
                    return Err(ProvisionError::Conflict(
                        "server_not_stopped: resize needs the server off".into(),
                    ));
                }
                Ok(op(&self
                    .api
                    .post(
                        &format!("/servers/{id}/actions/change_type"),
                        &json!({ "server_type": want, "upgrade_disk": false }),
                    )
                    .await?["action"]))
            }
            ResizeTarget::Volume { volume, size_gb } => {
                let id = id_of(&volume.provider_id)?;
                let have = self.api.get(&format!("/volumes/{id}")).await?["volume"]["size"]
                    .as_u64()
                    .unwrap_or(0);
                match u64::from(size_gb).cmp(&have) {
                    std::cmp::Ordering::Equal => Ok(noop()),
                    std::cmp::Ordering::Less => {
                        Err(ProvisionError::InvalidRequest("volumes only grow".into()))
                    }
                    std::cmp::Ordering::Greater => Ok(op(&self
                        .api
                        .post(
                            &format!("/volumes/{id}/actions/resize"),
                            &json!({ "size": size_gb }),
                        )
                        .await?["action"])),
                }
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
                let id = id_of(&m.provider_id)?;
                match self.server(id).await {
                    Err(ProvisionError::NotFound(_)) => true,
                    Err(e) => return Err(e),
                    Ok(server) => {
                        owned(
                            &server,
                            &["agent-instance", "eval-runner"],
                            Some(&m.machine_id),
                        )?;
                        let p = self
                            .api
                            .post(
                                &format!("/servers/{id}/actions/change_protection"),
                                &json!({ "delete": false, "rebuild": false }),
                            )
                            .await?;
                        self.wait_handle(&p["action"], self.timings.action).await?;
                        let d = self
                            .api
                            .call(Method::DELETE, &format!("/servers/{id}"), None)
                            .await?;
                        self.wait_handle(&d["action"], self.timings.delete).await?;
                        self.gone(&format!("/servers/{id}")).await?
                    }
                }
            }
            DestroyTarget::Volume(v) => {
                let id = id_of(&v.provider_id)?;
                match self.api.get(&format!("/volumes/{id}")).await {
                    Err(ProvisionError::NotFound(_)) => true,
                    Err(e) => return Err(e),
                    Ok(vol) => {
                        owned(&vol["volume"], &["agent-volume"], None)?;
                        if !vol["volume"]["server"].is_null() {
                            let d = self
                                .api
                                .post(&format!("/volumes/{id}/actions/detach"), &json!({}))
                                .await?;
                            self.wait_handle(&d["action"], self.timings.action).await?;
                        }
                        let p = self
                            .api
                            .post(
                                &format!("/volumes/{id}/actions/change_protection"),
                                &json!({ "delete": false }),
                            )
                            .await?;
                        self.wait_handle(&p["action"], self.timings.action).await?;
                        self.api
                            .call(Method::DELETE, &format!("/volumes/{id}"), None)
                            .await?;
                        self.gone(&format!("/volumes/{id}")).await?
                    }
                }
            }
            DestroyTarget::Snapshot(s) => {
                let id = id_of(&s.provider_id)?;
                match self.api.get(&format!("/images/{id}")).await {
                    Err(ProvisionError::NotFound(_)) => {}
                    Err(e) => return Err(e),
                    // Never the base image itself: only snapshots this provisioner took of a machine.
                    Ok(image) => owned(
                        &image["image"],
                        &["agent-root-snapshot", "agent-forensic"],
                        None,
                    )?,
                }
                match self
                    .api
                    .call(Method::DELETE, &format!("/images/{id}"), None)
                    .await
                {
                    Ok(_) | Err(ProvisionError::NotFound(_)) => {
                        self.gone(&format!("/images/{id}")).await?
                    }
                    Err(e) => return Err(e),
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
        let id = id_of(&m.provider_id)?;
        match self.server(id).await {
            Ok(server) => Ok(status_of(&server)),
            Err(ProvisionError::NotFound(_)) => Ok(MachineStatus {
                state: MachineState::Missing,
                location: String::new(),
                size_name: String::new(),
                image_id: String::new(),
                protection: false,
                volumes: Vec::new(),
                provider_raw: "404".to_owned(),
            }),
            Err(e) => Err(e),
        }
    }

    async fn attach_volume(
        &self,
        m: Option<&MachineRef>,
        op_req: VolumeAttach,
        idem: IdempotencyKey,
    ) -> ProvisionResult<VolumeAttachment> {
        let attachment = |v: &Value, machine: Option<&MachineRef>| VolumeAttachment {
            volume: VolumeRef {
                provider_id: v["id"].as_u64().map(|i| i.to_string()).unwrap_or_default(),
                name: v["name"].as_str().unwrap_or_default().to_owned(),
            },
            machine: machine.cloned(),
            device_hint: v["linux_device"].as_str().map(str::to_owned),
        };
        match op_req {
            VolumeAttach::CreateAndAttach {
                name,
                size_gb,
                location,
                labels,
            } => {
                let mut labels = labels;
                labels.insert(key("idem"), idem_label(&idem));
                if let Some(v) = self
                    .find_one(
                        "/volumes",
                        "volumes",
                        &BTreeMap::from([(key("idem"), idem_label(&idem))]),
                    )
                    .await?
                {
                    return Ok(attachment(&v, m));
                }
                let mut body = json!({ "name": name, "size": size_gb, "labels": labels, "format": Value::Null, "automount": false });
                match m {
                    Some(m) => body["server"] = json!(id_of(&m.provider_id)?),
                    None => body["location"] = json!(location),
                }
                let created = self.api.post("/volumes", &body).await?;
                self.wait_handle(&created["action"], self.timings.action)
                    .await?;
                let id = created["volume"]["id"].as_u64().unwrap_or_default();
                let p = self
                    .api
                    .post(
                        &format!("/volumes/{id}/actions/change_protection"),
                        &json!({ "delete": true }),
                    )
                    .await?;
                self.wait_handle(&p["action"], self.timings.action).await?;
                Ok(attachment(&created["volume"], m))
            }
            VolumeAttach::Attach(v) => {
                let machine = m.ok_or_else(|| {
                    ProvisionError::InvalidRequest("attach needs a machine".into())
                })?;
                let id = id_of(&v.provider_id)?;
                let current = self.api.get(&format!("/volumes/{id}")).await?["volume"].clone();
                owned(&current, &["agent-volume"], None)?;
                if current["server"].as_u64().map(|s| s.to_string())
                    != Some(machine.provider_id.clone())
                {
                    let a = self
                        .api
                        .post(
                            &format!("/volumes/{id}/actions/attach"),
                            &json!({ "server": id_of(&machine.provider_id)?, "automount": false }),
                        )
                        .await?;
                    self.wait_handle(&a["action"], self.timings.action).await?;
                }
                Ok(attachment(&current, Some(machine)))
            }
            VolumeAttach::Detach(v) => {
                let id = id_of(&v.provider_id)?;
                let current = self.api.get(&format!("/volumes/{id}")).await?["volume"].clone();
                if !current["server"].is_null() {
                    let d = self
                        .api
                        .post(&format!("/volumes/{id}/actions/detach"), &json!({}))
                        .await?;
                    self.wait_handle(&d["action"], self.timings.action).await?;
                }
                Ok(attachment(&current, None))
            }
            VolumeAttach::Move { volume, to } => {
                // Hetzner: detach + attach (PS §3.1).
                self.attach_volume(
                    None,
                    VolumeAttach::Detach(volume.clone()),
                    sub_key(&idem, "detach"),
                )
                .await?;
                self.attach_volume(
                    Some(&to),
                    VolumeAttach::Attach(volume),
                    sub_key(&idem, "attach"),
                )
                .await
            }
        }
    }

    async fn isolate_network(
        &self,
        m: &MachineRef,
        mode: NetworkMode,
        _idem: IdempotencyKey,
    ) -> ProvisionResult<OpHandle> {
        let id = id_of(&m.provider_id)?;
        let (value, firewall) = match mode {
            // The tag swap to tag:quarantine is the tailnet's; the provider firewall stays
            // (PS §3.1).
            NetworkMode::Quarantine => return Ok(noop()),
            NetworkMode::Allowlisted(_) => {
                let fw = self
                    .ensure_firewall(
                        &self.settings.firewall_name,
                        self.default_rules(),
                        &Self::default_selector(),
                    )
                    .await?;
                (NET_ALLOWLISTED, fw)
            }
            NetworkMode::DenyAll => {
                // Re-checked on every use: a firewall edited by hand must not turn deny-all into allow-all.
                let fw = self
                    .ensure_firewall(
                        &self.settings.denyall_firewall_name,
                        Self::denyall_rules(),
                        &Self::denyall_selector(),
                    )
                    .await?;
                (NET_DENYALL, fw)
            }
        };
        self.baseline().await?;
        let server = self.server(id).await?;
        owned(
            &server,
            &["agent-instance", "eval-runner"],
            Some(&m.machine_id),
        )?;
        let mut labels = labels_of(&server["labels"]);
        if labels.insert(key("network"), value.to_owned()).as_deref() != Some(value) {
            self.api
                .call(
                    Method::PUT,
                    &format!("/servers/{id}"),
                    Some(&json!({ "labels": labels })),
                )
                .await?;
        }
        // Label-selector firewalls apply asynchronously: wait until the right one is applied.
        let deadline = tokio::time::Instant::now() + self.timings.action;
        loop {
            let s = self.server(id).await?;
            let applied = s["public_net"]["firewalls"].as_array().is_some_and(|fws| {
                fws.iter()
                    .any(|f| f["id"].as_u64() == Some(firewall) && f["status"] == "applied")
                    && fws.len() == 1
            });
            if applied {
                return Ok(noop());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ProvisionError::Timeout(format!(
                    "firewall {firewall} on server {id}"
                )));
            }
            tokio::time::sleep(self.api.poll).await;
        }
    }

    async fn wait(&self, handle: &OpHandle, timeout: Duration) -> ProvisionResult<OpOutcome> {
        if handle.provider_op_id == NOOP {
            return Ok(OpOutcome::Succeeded);
        }
        let id = id_of(&handle.provider_op_id)?;
        match self.api.wait_action(id, timeout).await {
            Ok(()) => Ok(OpOutcome::Succeeded),
            Err(
                e @ (ProvisionError::Timeout(_)
                | ProvisionError::ProviderUnavailable(_)
                | ProvisionError::Unauthorized),
            ) => Err(e),
            Err(e) => Ok(OpOutcome::Failed {
                code: e.http().code.to_owned(),
                message: e.to_string(),
            }),
        }
    }

    async fn resolve_image(&self, sel: &ImageSelector) -> ProvisionResult<ImageRef> {
        if sel.format != ImageFormat::HetznerSnapshot {
            return Err(ProvisionError::InvalidRequest(format!(
                "Hetzner serves snapshots, not {:?}",
                sel.format
            )));
        }
        let mut terms = vec![
            format!("{}=agent-image", key("role")),
            format!("{}={}", key("image-family"), sel.family),
            // An image built without the runtime binary is never selected (spec 015 decision 4).
            format!("{}!=pending", key("runtime")),
        ];
        match &sel.version {
            Some(v) => terms.push(format!("{}={v}", key("image-version"))),
            None => terms.push(format!("{}={}", key("channel"), sel.channel)),
        }
        let images = self
            .api
            .list(
                "/images",
                "images",
                &[
                    ("type", "snapshot".to_owned()),
                    ("status", "available".to_owned()),
                    ("label_selector", terms.join(",")),
                ],
            )
            .await?;
        let newest = images
            .iter()
            .max_by_key(|i| i["created"].as_str().unwrap_or_default().to_owned())
            .ok_or_else(|| {
                ProvisionError::ImageNotFound(format!(
                    "{} {}",
                    sel.family,
                    sel.version.as_deref().unwrap_or(&sel.channel)
                ))
            })?;
        Ok(ImageRef {
            version: labels_of(&newest["labels"])
                .get(&key("image-version"))
                .cloned()
                .unwrap_or_default(),
            provider_image: newest["id"]
                .as_u64()
                .map(|i| i.to_string())
                .unwrap_or_default(),
        })
    }

    async fn find_by_labels(&self, sel: &LabelSelector) -> ProvisionResult<Vec<ProviderResource>> {
        // Only what this provisioner created, never the whole project (an empty selector matches all).
        let mut wanted = sel.0.clone();
        wanted.insert(key("managed-by"), MANAGED_BY.to_owned());
        let s = selector(&wanted);
        let mut out = Vec::new();
        for (path, k, kind) in [
            ("/servers", "servers", "server"),
            ("/volumes", "volumes", "volume"),
            ("/images", "images", "image"),
            ("/placement_groups", "placement_groups", "placement_group"),
        ] {
            for item in self
                .api
                .list(path, k, &[("label_selector", s.clone())])
                .await?
            {
                out.push(ProviderResource {
                    kind: kind.to_owned(),
                    provider_id: item["id"]
                        .as_u64()
                        .map(|i| i.to_string())
                        .unwrap_or_default(),
                    labels: labels_of(&item["labels"]),
                });
            }
        }
        Ok(out)
    }

    async fn capacity(
        &self,
        placement: &Placement,
        size: &MachineSize,
    ) -> ProvisionResult<CapacityReport> {
        let server_type = self.server_type(size.class)?;
        let location_ok = self.available_locations(placement, &server_type).await?;
        let managed = BTreeMap::from([(key("managed-by"), "ever-one-provisioner".to_owned())]);
        let used = self
            .api
            .list(
                "/servers",
                "servers",
                &[("label_selector", selector(&managed))],
            )
            .await?
            .len();
        Ok(CapacityReport {
            size_available: !location_ok.is_empty(),
            location_ok,
            project_used: u32::try_from(used).unwrap_or(u32::MAX),
            project_limit: self.settings.project_server_limit,
        })
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the PS §2C probe list, one probe after another"
    )]
    async fn verify(&self, target: &TargetConfig) -> ProvisionResult<VerifyReport> {
        let mut checks = Vec::new();
        let started = Instant::now();
        let probe =
            |check: &str, class: &str, required: bool, ok: bool, detail: String, since: Instant| {
                VerifyCheck {
                    check: check.to_owned(),
                    class: class.to_owned(),
                    required,
                    ok,
                    detail,
                    duration_ms: u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX),
                }
            };
        let locations = match self.api.get("/locations").await {
            Ok(v) => {
                checks.push(probe(
                    "api_reachable",
                    "reachability",
                    true,
                    true,
                    "GET /locations".into(),
                    started,
                ));
                v["locations"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|l| l["name"].as_str().map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            }
            Err(e) => {
                checks.push(probe(
                    "api_reachable",
                    "reachability",
                    true,
                    false,
                    e.to_string(),
                    started,
                ));
                Vec::new()
            }
        };
        let t = Instant::now();
        let name = format!(
            "verify-probe-{}",
            OffsetDateTime::now_utc().unix_timestamp_nanos() % 1_000_000_000
        );
        let body = json!({ "name": name, "type": "spread", "labels": { key("role"): "verify-probe", key("managed-by"): "ever-one-provisioner" } });
        match self.api.post("/placement_groups", &body).await {
            Ok(v) => {
                let id = v["placement_group"]["id"].as_u64().unwrap_or_default();
                let deleted = self
                    .api
                    .call(Method::DELETE, &format!("/placement_groups/{id}"), None)
                    .await
                    .is_ok();
                checks.push(probe(
                    "token_read_write",
                    "permission_positive",
                    true,
                    deleted,
                    format!(
                        "created and {} placement group {name}",
                        if deleted {
                            "deleted"
                        } else {
                            "could not delete"
                        }
                    ),
                    t,
                ));
            }
            Err(e) => checks.push(probe(
                "token_read_write",
                "permission_positive",
                true,
                false,
                e.to_string(),
                t,
            )),
        }
        let t = Instant::now();
        match self
            .api
            .list(
                "/firewalls",
                "firewalls",
                &[("name", self.settings.firewall_name.clone())],
            )
            .await
        {
            Ok(f) => checks.push(probe(
                "firewall_present_or_creatable",
                "capability",
                true,
                true,
                if f.is_empty() {
                    format!(
                        "{} absent; created on first use",
                        self.settings.firewall_name
                    )
                } else {
                    format!("{} present", self.settings.firewall_name)
                },
                t,
            )),
            Err(e) => checks.push(probe(
                "firewall_present_or_creatable",
                "capability",
                true,
                false,
                e.to_string(),
                t,
            )),
        }
        let t = Instant::now();
        let declared = if self.settings.locations.is_empty() {
            locations.clone()
        } else {
            self.settings.locations.clone()
        };
        let standard = self.server_type(SizeClass::Standard)?;
        let offered = self
            .available_locations(
                &Placement {
                    target: target.target_id.clone(),
                    region: String::new(),
                    locations: declared.clone(),
                    spread_group: None,
                },
                &standard,
            )
            .await
            .unwrap_or_default();
        let missing: Vec<&String> = declared.iter().filter(|l| !offered.contains(l)).collect();
        checks.push(probe(
            "locations_offer_sizes",
            "capability",
            true,
            missing.is_empty(),
            if missing.is_empty() {
                format!("{} available in {}", standard, declared.join(", "))
            } else {
                format!("{standard} not available in {missing:?}")
            },
            t,
        ));
        let observed: Vec<String> = declared
            .iter()
            .filter(|l| locations.contains(l))
            .cloned()
            .collect();
        let ok = checks.iter().all(|c| c.ok || !c.required);
        Ok(VerifyReport {
            target_id: target.target_id.clone(),
            backend: "hetzner".to_owned(),
            verified_at: OffsetDateTime::now_utc(),
            ok,
            checks,
            isolation_modes: vec![Isolation::Vm],
            credential_scope: "minimal".to_owned(),
            residency_ok: observed.len() == declared.len(),
            locations_observed: observed,
            next_verify_at: Some(OffsetDateTime::now_utc() + time::Duration::days(1)),
        })
    }

    async fn price(
        &self,
        size: &MachineSize,
        placement: &Placement,
        _isolation: Isolation,
    ) -> ProvisionResult<PriceQuote> {
        let server_type = self.server_type(size.class)?;
        let pricing = self.pricing().await?;
        let p = &pricing["pricing"];
        let location = placement
            .locations
            .first()
            .or_else(|| self.settings.locations.first())
            .cloned()
            .unwrap_or_else(|| "fsn1".to_owned());
        let hourly = p["server_types"]
            .as_array()
            .and_then(|a| a.iter().find(|t| t["name"] == server_type.as_str()))
            .and_then(|t| t["prices"].as_array())
            .and_then(|a| a.iter().find(|x| x["location"] == location.as_str()))
            .map(|x| dec(&x["price_hourly"]["net"]))
            .ok_or_else(|| {
                ProvisionError::InvalidRequest(format!("no price for {server_type} in {location}"))
            })?;
        let ipv4 = p["primary_ips"]
            .as_array()
            .and_then(|a| a.iter().find(|x| x["type"] == "ipv4"))
            .and_then(|x| x["prices"].as_array())
            .and_then(|a| a.iter().find(|x| x["location"] == location.as_str()))
            .map(|x| dec(&x["price_monthly"]["net"]))
            .unwrap_or_default();
        Ok(PriceQuote {
            eur_per_hour_running: hourly,
            // A5: Hetzner bills a powered-off server in full.
            eur_per_hour_stopped: hourly,
            eur_per_gb_month_volume: dec(&p["volume"]["price_per_gb_month"]["net"]),
            eur_per_month_ipv4: if self.settings.enable_ipv4 {
                ipv4
            } else {
                Decimal::ZERO
            },
            basis: CostBasis::ProviderPricing,
            price_ref: format!("hetzner:/pricing:{location}:{server_type}"),
            valid_at: OffsetDateTime::now_utc(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::sentinel_public_key;

    #[test]
    fn the_sentinel_key_is_an_openssh_ed25519_public_key() {
        let k = sentinel_public_key().unwrap();
        let mut parts = k.split(' ');
        assert_eq!(parts.next(), Some("ssh-ed25519"));
        let blob = parts.next().unwrap();
        assert_eq!(blob.len(), 68, "base64 of 4+11+4+32 bytes");
        assert_ne!(
            k,
            sentinel_public_key().unwrap(),
            "a fresh key each time; the private half is never kept"
        );
    }
}
