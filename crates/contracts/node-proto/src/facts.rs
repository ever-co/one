//! What a node says about itself (decision 17). The agent sends its facts in `hello`, answers the
//! `facts` command with them, and sends them again whenever its boot id changes. Every field is
//! optional: an agent reports what its host exposes, and a fact this build does not name travels
//! in [`Facts::extra`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a cloud machine's own metadata address says of it (spec 025 / H04): read when the agent
/// starts, 150 ms at most per address, never inside a container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Cloud {
    /// The provider (`aws`, `gcp`, `azure`, `digitalocean`, `hetzner`).
    pub provider: String,
    /// The region (`eu-central-1`, `fsn1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The zone (`eu-central-1a`, `fsn1-dc14`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// The machine's type (`t3.medium`, `e2-standard-2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_type: Option<String>,
    /// The provider's id of the machine (compared with the server's `provider_ref` when it links).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
}

/// The container engine on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Engine {
    /// `docker`, `podman`.
    pub name: String,
    /// The engine's version.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// The engine API version.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_version: String,
    /// The engine runs without root.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rootless: bool,
}

/// The distribution, from `/etc/os-release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Distribution {
    /// `ID` (`debian`, `ubuntu`, `almalinux`).
    pub id: String,
    /// `VERSION_ID`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// `PRETTY_NAME`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// `ID_LIKE`, split.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub like: Vec<String>,
}

/// One mounted filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Disk {
    /// Where it is mounted.
    pub mount: String,
    /// Its filesystem type.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fs: String,
    /// Its size.
    pub size_mib: u64,
    /// What is free for an unprivileged writer.
    pub free_mib: u64,
}

/// The node's addresses, by family and reach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Addresses {
    /// Public IPv4 addresses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub public_v4: Vec<String>,
    /// Public IPv6 addresses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub public_v6: Vec<String>,
    /// Private IPv4 addresses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_v4: Vec<String>,
    /// Private IPv6 addresses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_v6: Vec<String>,
}

impl Addresses {
    /// Whether no address is known.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.public_v4.is_empty()
            && self.public_v6.is_empty()
            && self.private_v4.is_empty()
            && self.private_v6.is_empty()
    }
}

/// A node's facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Facts {
    /// The host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// The operating system (`linux`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// The architecture as the agent was built (`x86_64`, `aarch64`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// The kernel release (`6.8.0-45-generic`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    /// The distribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distribution: Option<Distribution>,
    /// The cgroup hierarchy: `v2`, `v1` or `hybrid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    /// Whether systemd is the init system.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub systemd: Option<bool>,
    /// The container engine, when one answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    /// The CPU model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_model: Option<String>,
    /// Logical CPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u64>,
    /// Mounted filesystems that hold data (the root, the engine's data root, volumes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<Disk>,
    /// Addresses.
    #[serde(default, skip_serializing_if = "Addresses::is_empty")]
    pub addresses: Addresses,
    /// Whether a GPU is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<bool>,
    /// The GPUs found (vendor and model).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<String>,
    /// The virtualization the host runs under (`kvm`, `docker`, `none`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtualization: Option<String>,
    /// The cloud provider, from the machine's own metadata, when it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_hint: Option<String>,
    /// The region, from the machine's own metadata, when it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region_hint: Option<String>,
    /// What the machine's cloud metadata says of it, when it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<Cloud>,
    /// Facts later specs add (for example `power`), by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::Facts;

    #[test]
    fn empty_facts_are_an_empty_object_and_unknown_fields_are_ignored() {
        assert_eq!(
            serde_json::to_value(Facts::default()).unwrap(),
            serde_json::json!({})
        );
        let facts: Facts = serde_json::from_value(serde_json::json!({
            "arch": "aarch64",
            "a_fact_of_a_newer_agent": { "x": 1 },
            "extra": { "power": { "battery": true } },
        }))
        .unwrap();
        assert_eq!(facts.arch.as_deref(), Some("aarch64"));
        assert_eq!(facts.extra["power"]["battery"], true);
    }
}
