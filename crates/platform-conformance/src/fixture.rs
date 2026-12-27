//! The conformance fixture: the callers, platform targets, default policy and default quota both
//! implementations are configured with before the suite runs, so its expectations are concrete.

use serde_json::{Value, json};

/// The first consumer (registered for both APIs; `engagement` is a required label, as for Ever Ops).
pub const CALLER_A: &str = "conformance-a";
/// The second consumer (registered for both APIs, no required label).
pub const CALLER_B: &str = "conformance-b";
/// A caller with a valid identity that neither API registered.
pub const STRANGER: &str = "conformance-stranger";

/// The default quota both implementations use: machines, running, vCPU, provisioning.
pub const DEFAULT_QUOTA: [u32; 4] = [10, 8, 40, 3];

/// The tenant of [`CALLER_A`] that the `conf-pve` target admits.
pub const ADMITTED_TENANT: &str = "admitted";

/// The fixture's platform targets (`provisioner.platform_targets` / `FakeConfig::platform_targets`).
#[must_use]
pub fn platform_targets() -> Value {
    json!([
        { "target_id": "conf-hetzner-eu", "backend": "hetzner", "locations": ["fsn1", "nbg1"], "regions": ["eu-central"], "residency_codes": ["eu", "eu-de"],
          "cost_model": { "kind": "rate_card", "rate_card": { "eur_per_vcpu_hour": "0.004", "eur_per_gb_ram_hour": "0.001", "eur_per_gb_disk_month": "0.05", "eur_per_ipv4_month": "0.6" } } },
        { "target_id": "conf-hetzner-us", "backend": "hetzner", "locations": ["ash"], "regions": ["us-east"], "residency_codes": ["us-east"],
          "cost_model": { "kind": "provider_pricing" } },
        { "target_id": "conf-k8s", "backend": "k8s", "locations": ["cluster-1"], "regions": ["eu-central"], "residency_codes": ["eu"], "isolation_modes": ["sandbox"],
          "cost_model": { "kind": "rate_card", "rate_card": { "eur_per_vcpu_hour": "0.002", "eur_per_gb_ram_hour": "0.0005", "eur_per_gb_disk_month": "0.04" } } },
        { "target_id": "conf-pve", "backend": "proxmox", "locations": ["pve"], "regions": ["homelab"], "residency_codes": ["homelab"], "admits": [format!("{CALLER_A}/{ADMITTED_TENANT}")],
          "limits": { "max_machines": 6 },
          "cost_model": { "kind": "rate_card", "rate_card": { "eur_per_vcpu_hour": "0.001", "eur_per_gb_ram_hour": "0.0002", "eur_per_gb_disk_month": "0.02" } } }
    ])
}

/// The fixture's platform default policy.
#[must_use]
pub fn default_policy() -> Value {
    json!({ "allowed_backends": ["hetzner", "k8s", "proxmox"], "default_backend": "hetzner", "k8s_isolation": "sandbox" })
}

/// The real service's plugin configuration for the fixture (`ONE_PLUGIN_CONFIG` entries).
#[must_use]
pub fn service_plugin_config() -> Value {
    let [machines, running, vcpu, provisioning] = DEFAULT_QUOTA;
    json!({
        "provisioner": {
            "callers": { CALLER_A: { "required_labels": ["engagement"] }, CALLER_B: {} },
            "platform_targets": platform_targets(),
            "default_policy": default_policy(),
            "default_quota": { "max_machines": machines, "max_running": running, "max_vcpu": vcpu, "max_concurrent_provisioning": provisioning }
        },
        // Spec 017: one provider and one price so registrations resolve (example values, not a
        // price list), and the memory token sink (tests only).
        "inference-gateway": {
            "callers": [CALLER_A, CALLER_B],
            "model_providers": { "anthropic": { "wire": "anthropic", "base_url": "http://127.0.0.1:9", "regions": ["eu-strict", "us"] } },
            "prices": [{ "model": "anthropic/claude-sonnet-5-5", "input_per_m": "3", "output_per_m": "15" }],
            "token_sink": { "kind": "memory" },
            "allow_memory_sink": true
        },
        "provisioner-k8s": { "enabled": true },
        "provisioner-hetzner": { "enabled": true },
        "provisioner-proxmox": { "enabled": true }
    })
}

/// The fake's configuration for the fixture (a `FakeConfig` as JSON).
#[must_use]
pub fn fake_config() -> Value {
    json!({
        "callers": { CALLER_A: ["engagement"], CALLER_B: [] },
        "inference_callers": [CALLER_A, CALLER_B],
        "env": "dev",
        "platform_targets": platform_targets(),
        "default_policy": default_policy(),
        "default_quota": DEFAULT_QUOTA,
        "global_max_machines": 500,
        "boot_delay_ms": 0,
        "duplicate_events": false,
        "releases": [],
        "images": []
    })
}
