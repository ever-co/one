//! Names, labels and tags every backend puts on its resources (provisioning spec §1, §3.3), computed
//! once so the backends cannot drift: the `one.ever.co/*` labels, the Proxmox tags and description
//! line, `ag-<short10>` / `agv-<short10>`, and the idempotency label.

use std::collections::BTreeMap;

use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::{IdempotencyKey, Labels};

/// The label prefix (PS §1 `LABEL_PREFIX`).
pub const PREFIX: &str = "one.ever.co";

/// `<prefix>/<name>`.
#[must_use]
pub fn key(name: &str) -> String {
    format!("{PREFIX}/{name}")
}

/// The last 10 ASCII alphanumerics of an id, lowercased (`ins_01JBX…P5K7AZ` → `m1n0p5k7az`); ids
/// with fewer are used whole. Hostnames, volume names and tags use it (PS §1).
#[must_use]
pub fn short10(id: &str) -> String {
    let chars: Vec<char> = id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    chars[chars.len().saturating_sub(10)..].iter().collect()
}

/// `ag-<short10>`: hostname, Hetzner server name, Tailscale hostname (PS §1).
#[must_use]
pub fn hostname(instance_id: &str) -> String {
    format!("ag-{}", short10(instance_id))
}

/// `agv-<short10>`: the data volume (PS §1).
#[must_use]
pub fn volume_name(instance_id: &str) -> String {
    format!("agv-{}", short10(instance_id))
}

/// The value of `one.ever.co/idem` for a key: the first 26 characters of the lowercase base32 of
/// SHA-256(key) (PS §1, §3.3). Lowercase so it is also a valid Proxmox tag.
#[must_use]
pub fn idem_label(key: &IdempotencyKey) -> String {
    let digest = Sha256::digest(key.as_str().as_bytes());
    let mut out = base32_lower(&digest);
    out.truncate(26);
    out
}

/// A suffixed idempotency key for a sub-resource of one step (`<key>/volume`), as long as it fits.
#[must_use]
pub fn sub_key(key: &IdempotencyKey, suffix: &str) -> IdempotencyKey {
    let hash = idem_label(key);
    IdempotencyKey::new(&format!("{}:{suffix}", &hash[..16])).unwrap_or_else(|| key.clone())
}

fn base32_lower(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity(bytes.len() * 8 / 5 + 1);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &b in bytes {
        buffer = (buffer << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[((buffer >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((buffer << (5 - bits)) & 31) as usize]));
    }
    out
}

/// `h-<first 16 hex of sha256>`: a stable stand-in for a value a backend cannot carry.
#[must_use]
pub fn hashed(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut out = String::from("h-");
    for b in &digest[..8] {
        out.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    out
}

/// A label value both Hetzner and Kubernetes accept (≤ 63, alphanumeric at both ends, `-_.` inside, or
/// empty); anything else becomes [`hashed`] — never dropped (PS §1).
#[must_use]
pub fn label_value(value: &str) -> String {
    let ok_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let ok = value.is_empty()
        || (value.len() <= 63
            && value.chars().all(ok_char)
            && value.starts_with(|c: char| c.is_ascii_alphanumeric())
            && value.ends_with(|c: char| c.is_ascii_alphanumeric()));
    if ok { value.to_owned() } else { hashed(value) }
}

/// A Proxmox tag (`[a-z0-9_-]`, PS §1): lowercase, other characters replaced by `-`.
#[must_use]
pub fn tag(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// What a machine's labels are made of (every value comes from the request or Ever One's row, never
/// from a lookup, PS §1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MachineLabels {
    /// The caller (`ever-ops`).
    pub caller: String,
    /// `prod`, `stage` or `dev`.
    pub env: String,
    /// The caller's instance id.
    pub instance_id: String,
    /// Ever One's machine id (`mch_…`).
    pub machine_id: String,
    /// The target.
    pub target_id: String,
    /// The tenant.
    pub tenant_id: String,
    /// The client, if any.
    pub client_id: Option<String>,
    /// `production`, `trial` or `eval`.
    pub mode: String,
    /// Operated (`true`) or automated (`false`).
    pub managed: bool,
    /// `sandbox` or `vm`.
    pub isolation: String,
    /// The image version (`2026.10`), when known.
    pub image_version: Option<String>,
    /// The caller's opaque labels (≤ 8).
    pub caller_labels: BTreeMap<String, Option<String>>,
}

fn strip_prefix(id: &str) -> &str {
    id.split_once('_').map_or(id, |(_, rest)| rest)
}

impl MachineLabels {
    /// The `one.ever.co/*` labels of PS §1 for a resource of `role` (`agent-instance`,
    /// `agent-volume`, `agent-forensic`, …), with the idempotency label when the call has a key.
    #[must_use]
    pub fn labels(&self, role: &str, idem: Option<&IdempotencyKey>) -> Labels {
        let mut l = Labels::new();
        let mut put = |name: &str, value: &str| {
            l.insert(key(name), label_value(value));
        };
        put("managed-by", "ever-one-provisioner");
        put("caller", &self.caller);
        put("env", &self.env);
        put("role", role);
        put("instance", strip_prefix(&self.instance_id));
        put("machine", strip_prefix(&self.machine_id));
        put("target", &self.target_id);
        put("tenant", strip_prefix(&self.tenant_id));
        if let Some(client) = &self.client_id {
            put("client", strip_prefix(client));
        }
        put("mode", &self.mode);
        put("managed", if self.managed { "true" } else { "false" });
        put("isolation", &self.isolation);
        if let Some(version) = &self.image_version {
            put("image-version", version);
        }
        put("cost-center", "agents");
        for (k, v) in &self.caller_labels {
            let name = format!("l-{}", k.replace('_', "-"));
            put(&name, v.as_deref().unwrap_or(""));
        }
        if let Some(idem) = idem {
            put("idem", &idem_label(idem));
        }
        l
    }
}

/// The Proxmox tags of PS §1 from a machine's labels: `ever-agent`, `env-…`, `ins-…`, `prv-…`, `cus-…`,
/// `tme-…`, `tgt-…`, `img-…`, plus `idem-…` for the idempotent lookup (PS §3.3).
#[must_use]
pub fn proxmox_tags(labels: &Labels) -> Vec<String> {
    let get = |name: &str| labels.get(&key(name)).filter(|v| !v.is_empty());
    let mut tags = vec!["ever-agent".to_owned()];
    if let Some(env) = get("env") {
        tags.push(tag(&format!("env-{env}")));
    }
    for (name, prefix) in [
        ("instance", "ins"),
        ("tenant", "prv"),
        ("client", "cus"),
        ("l-team-engagement", "tme"),
    ] {
        if let Some(v) = get(name) {
            tags.push(format!("{prefix}-{}", short10(v)));
        }
    }
    if let Some(target) = get("target") {
        tags.push(tag(&format!("tgt-{target}")));
    }
    if let Some(version) = get("image-version") {
        tags.push(tag(&format!("img-{}", version.replace('.', "-"))));
    }
    if let Some(idem) = get("idem") {
        tags.push(tag(&format!("idem-{idem}")));
    }
    tags
}

/// The one-line `ever-agent:{…}` description Proxmox VMs carry with every label (PS §1).
#[must_use]
pub fn description_line(labels: &Labels) -> String {
    let map: serde_json::Map<String, Value> = labels
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    format!("ever-agent:{}", Value::Object(map))
}

/// The labels of a Proxmox description line, if it is one.
#[must_use]
pub fn parse_description(description: &str) -> Option<Labels> {
    let json = description
        .lines()
        .find_map(|l| l.trim().strip_prefix("ever-agent:"))?;
    let map: serde_json::Map<String, Value> = serde_json::from_str(json).ok()?;
    Some(
        map.into_iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_owned())))
            .collect(),
    )
}

/// A Hetzner / Kubernetes `label_selector` for exact matches (`k=v,k2=v2`).
#[must_use]
pub fn selector(labels: &Labels) -> String {
    labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Whether `have` carries every label of `want`.
#[must_use]
pub fn matches(have: &Labels, want: &Labels) -> bool {
    want.iter().all(|(k, v)| have.get(k) == Some(v))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        MachineLabels, description_line, hostname, idem_label, label_value, matches,
        parse_description, short10, volume_name,
    };
    use crate::IdempotencyKey;

    fn input() -> MachineLabels {
        MachineLabels {
            caller: "ever-ops".into(),
            env: "dev".into(),
            instance_id: "ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ".into(),
            machine_id: "mch_01JBXA00000000000000000000".into(),
            target_id: "hetzner-eu".into(),
            tenant_id: "prv_01JB0000000000Q2V6T4M1N0".into(),
            client_id: Some("org_01JC000000000000A8K3Z7W2P1".into()),
            mode: "production".into(),
            managed: true,
            isolation: "vm".into(),
            image_version: Some("2026.10".into()),
            caller_labels: BTreeMap::from([
                ("engagement".to_owned(), Some("01jd0000".to_owned())),
                (
                    "team_engagement".to_owned(),
                    Some("01jdteam000000xyz".to_owned()),
                ),
                ("agent".to_owned(), Some("juno-caldris".to_owned())),
                ("note".to_owned(), Some("has spaces!".to_owned())),
            ]),
        }
    }

    #[test]
    fn short_ids_and_names_follow_ps_1() {
        assert_eq!(short10("ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ"), "m1n0p5k7az");
        assert_eq!(short10("abc"), "abc");
        assert_eq!(
            short10("0192f4a0-7c3e-7d2a-9b1e-3c5d8e2f4a61"),
            "3c5d8e2f4a61"[2..]
        );
        assert_eq!(hostname("ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ"), "ag-m1n0p5k7az");
        assert_eq!(
            volume_name("ins_01JBX9W3R8Q2V6T4M1N0P5K7AZ"),
            "agv-m1n0p5k7az"
        );
    }

    #[test]
    fn the_idem_label_is_26_lowercase_base32_and_stable() {
        let key = IdempotencyKey::new("pjob_01J.create_machine").unwrap();
        let a = idem_label(&key);
        assert_eq!(a.len(), 26);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c))
        );
        assert_eq!(a, idem_label(&key));
        assert_ne!(
            a,
            idem_label(&IdempotencyKey::new("pjob_01J.other").unwrap())
        );
    }

    #[test]
    fn labels_carry_ps_1_and_hash_what_does_not_fit() {
        let key = IdempotencyKey::new("pjob_1.create").unwrap();
        let l = input().labels("agent-instance", Some(&key));
        assert_eq!(l["one.ever.co/managed-by"], "ever-one-provisioner");
        assert_eq!(l["one.ever.co/role"], "agent-instance");
        assert_eq!(l["one.ever.co/instance"], "01JBX9W3R8Q2V6T4M1N0P5K7AZ");
        assert_eq!(l["one.ever.co/tenant"], "01JB0000000000Q2V6T4M1N0");
        assert_eq!(l["one.ever.co/managed"], "true");
        assert_eq!(l["one.ever.co/l-team-engagement"], "01jdteam000000xyz");
        assert!(
            l["one.ever.co/l-note"].starts_with("h-"),
            "a value with spaces is hashed"
        );
        assert_eq!(l["one.ever.co/idem"], idem_label(&key));
        assert!(
            l.values().all(|v| label_value(v) == *v),
            "every value is valid"
        );
    }

    #[test]
    fn proxmox_tags_and_the_description_round_trip() {
        let m = input();
        let tags = super::proxmox_tags(&m.labels("agent-instance", None));
        assert_eq!(tags[0], "ever-agent");
        assert!(tags.contains(&"env-dev".to_owned()));
        assert!(tags.contains(&"ins-m1n0p5k7az".to_owned()));
        assert!(tags.contains(&"tgt-hetzner-eu".to_owned()));
        assert!(tags.contains(&"img-2026-10".to_owned()));
        assert!(tags.iter().any(|t| t.starts_with("tme-")));
        assert!(tags.contains(&"prv-q2v6t4m1n0".to_owned()));
        assert!(tags.iter().all(|t| {
            t.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        }));
        let labels = m.labels("agent-instance", None);
        let line = description_line(&labels);
        assert!(line.starts_with("ever-agent:{"));
        let back = parse_description(&format!("free text\n{line}")).unwrap();
        assert_eq!(back, labels);
        assert!(matches(
            &back,
            &BTreeMap::from([("one.ever.co/role".into(), "agent-instance".into())])
        ));
        assert!(parse_description("no line").is_none());
    }
}
