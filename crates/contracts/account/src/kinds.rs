//! The item kinds an account reports (spec 081 decision 4), and what may be stored about each.
//!
//! Each kind has an **allow-list of facts** ([`facts_of`]): anything else a provider answers is
//! dropped before an item exists ([`keep_facts`]), so a field such as a database's connection
//! string can never be stored even if a provider forgets to drop it. Facts are configuration
//! only: a bucket's contents and a database's contents are never listed.
//!
//! None of these kinds is adoptable through H59's `discovery.adopt`: what a person does with an
//! account's item ("Adopt server", "Import", "Attach") is offered by the `accounts` plugin.
//! Provider plugins register the kinds they report ([`register`]); the first registration of a
//! kind stays, so several providers registering the same kinds is harmless.

use std::collections::BTreeMap;

use ever_one_discovery_api::{ItemKinds, KindSpec};
use serde_json::Value;

/// A server (a virtual machine or a dedicated one).
pub const SERVER: &str = "cloud.server";
/// A provider-managed sandbox. It cannot be enrolled as a server.
pub const SANDBOX: &str = "cloud.sandbox";
/// A provider-retained disk or instance snapshot. Metadata only.
pub const SNAPSHOT: &str = "cloud.snapshot";
/// A block storage volume.
pub const VOLUME: &str = "cloud.volume";
/// A reserved or floating address.
pub const ADDRESS: &str = "cloud.address";
/// A firewall.
pub const FIREWALL: &str = "cloud.firewall";
/// A load balancer.
pub const BALANCER: &str = "cloud.balancer";
/// A managed database.
pub const DATABASE: &str = "cloud.database";
/// An object storage bucket.
pub const BUCKET: &str = "cloud.bucket";
/// A managed Kubernetes cluster.
pub const CLUSTER: &str = "cloud.cluster";
/// A DNS zone.
pub const ZONE: &str = "dns.zone";
/// A project at another platform (an app with its repository and settings).
pub const PROJECT: &str = "app.project";

/// Every account kind, in the order a page groups them.
pub const ALL: &[&str] = &[
    SERVER, SANDBOX, SNAPSHOT, VOLUME, ADDRESS, FIREWALL, BALANCER, DATABASE, BUCKET, CLUSTER,
    ZONE, PROJECT,
];

/// The kinds, as H59 registers them.
pub const SPECS: &[KindSpec] = &[
    KindSpec {
        id: SERVER,
        title: "Server",
        plural: "Servers",
        description: "A server of a connected cloud account.",
        adoptable: false,
        verbs: &[],
        summary: &["region", "size", "ipv4"],
    },
    KindSpec {
        id: SANDBOX,
        title: "Sandbox",
        plural: "Sandboxes",
        description: "A sandbox in a connected account. Inventory only.",
        adoptable: false,
        verbs: &[],
        summary: &["status", "size", "access"],
    },
    KindSpec {
        id: SNAPSHOT,
        title: "Snapshot",
        plural: "Snapshots",
        description: "Read-only metadata. The connected provider sets storage prices and retention.",
        adoptable: false,
        verbs: &[],
        summary: &["source_id", "region", "created_at"],
    },
    KindSpec {
        id: VOLUME,
        title: "Volume",
        plural: "Volumes",
        description: "A block storage volume of a connected cloud account.",
        adoptable: false,
        verbs: &[],
        summary: &["region", "size_gb", "attached"],
    },
    KindSpec {
        id: ADDRESS,
        title: "Address",
        plural: "Addresses",
        description: "A reserved address of a connected cloud account.",
        adoptable: false,
        verbs: &[],
        summary: &["ip", "region", "assigned"],
    },
    KindSpec {
        id: FIREWALL,
        title: "Firewall",
        plural: "Firewalls",
        description: "A firewall of a connected cloud account.",
        adoptable: false,
        verbs: &[],
        summary: &["applies_to_count"],
    },
    KindSpec {
        id: BALANCER,
        title: "Load balancer",
        plural: "Load balancers",
        description: "A load balancer of a connected cloud account.",
        adoptable: false,
        verbs: &[],
        summary: &["region", "ip", "targets_count"],
    },
    KindSpec {
        id: DATABASE,
        title: "Managed database",
        plural: "Managed databases",
        description: "A managed database of a connected cloud account (its configuration, never its data).",
        adoptable: false,
        verbs: &[],
        summary: &["engine", "version", "region"],
    },
    KindSpec {
        id: BUCKET,
        title: "Bucket",
        plural: "Buckets",
        description: "An object storage bucket of a connected cloud account (never its contents).",
        adoptable: false,
        verbs: &[],
        summary: &["region", "public"],
    },
    KindSpec {
        id: CLUSTER,
        title: "Kubernetes cluster",
        plural: "Kubernetes clusters",
        description: "A managed Kubernetes cluster of a connected cloud account.",
        adoptable: false,
        verbs: &[],
        summary: &["version", "region"],
    },
    KindSpec {
        id: ZONE,
        title: "DNS zone",
        plural: "DNS zones",
        description: "A DNS zone of a connected account (its records are listed, never changed).",
        adoptable: false,
        verbs: &[],
        summary: &["records", "name_servers"],
    },
    KindSpec {
        id: PROJECT,
        title: "Project",
        plural: "Projects",
        description: "A project at another platform: its repository, build settings, variable names and domains.",
        adoptable: false,
        verbs: &[],
        summary: &["repository", "framework", "last_deploy"],
    },
];

/// The facts that may be stored about an item of `kind` (plan §5.3); none for a kind that is not
/// an account kind.
#[must_use]
pub fn facts_of(kind: &str) -> &'static [&'static str] {
    match kind {
        SERVER => &[
            "region",
            "zone",
            "size",
            "vcpus",
            "memory_mib",
            "disk_gb",
            "arch",
            "image",
            "ipv4",
            "ipv6",
            "private_ipv4",
            "status",
            "created_at",
            "monthly_estimate",
            "estimate_basis",
            "one_node",
        ],
        SANDBOX => &["status", "size", "health", "access", "snapshot_available"],
        SNAPSHOT => &[
            "source_kind",
            "source_id",
            "region",
            "regions",
            "created_at",
            "expires_at",
            "status",
            "arch",
            "size_bytes",
            "size_gb",
            "size_gib",
            "min_disk_gb",
        ],
        VOLUME => &["region", "size_gb", "filesystem", "attached"],
        ADDRESS => &["ip", "family", "region", "assigned"],
        FIREWALL => &["inbound", "outbound_rules", "applies_to_count"],
        BALANCER => &["region", "ip", "forwarding", "health_path", "targets_count"],
        DATABASE => &[
            "engine", "version", "size", "nodes", "region", "status", "standby",
        ],
        BUCKET => &["region", "created_at", "versioning", "public"],
        CLUSTER => &["version", "region", "pools", "api_host", "ha"],
        ZONE => &["name", "records", "name_servers", "ttl"],
        PROJECT => &[
            "repository",
            "branch",
            "root",
            "framework",
            "build",
            "start",
            "output_dir",
            "runtime",
            "variables",
            "domains",
            "last_deploy",
        ],
        _ => &[],
    }
}

/// Whether a variable or option called `name` probably holds a secret (the secrets contract's rule
/// or the discovery redactor's, either).
#[must_use]
pub fn looks_secret(name: &str) -> bool {
    ever_one_secrets_api::looks::secret_name(name)
        || ever_one_discovery_api::redact::secret_like(name)
}

/// The longest variable name kept.
const MAX_VARIABLE_NAME: usize = 128;

/// An explicit point in time, including the offset. Never infer the local zone.
#[must_use]
pub fn valid_snapshot_time(value: &str) -> bool {
    value.len() <= 40
        && time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
            .is_ok()
}

/// A provider resource identifier in lowercase hyphenated UUID form, excluding nil.
#[must_use]
pub fn snapshot_uuid(id: &str) -> bool {
    id.len() == 36
        && id != "00000000-0000-0000-0000-000000000000"
        && id.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        })
}

fn snapshot_fact(name: &str, value: &Value) -> bool {
    // Allowing a key must never admit arbitrary provider JSON under that key.
    let word = |v: &Value| {
        v.as_str().is_some_and(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        })
    };
    match name {
        "source_kind" => matches!(value.as_str(), Some(SERVER | VOLUME)),
        "source_id" => value.as_str().is_some_and(|id| {
            snapshot_uuid(id)
                || (id.bytes().all(|c| c.is_ascii_digit())
                    && !id.starts_with('0')
                    && id.parse::<u64>().is_ok())
        }),
        "region" | "status" | "arch" => word(value),
        "regions" => value
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.len() <= 64 && a.iter().all(word)),
        "created_at" | "expires_at" => value.as_str().is_some_and(valid_snapshot_time),
        "size_bytes" | "min_disk_gb" => value.is_u64(),
        "size_gb" | "size_gib" => value.as_f64().is_some_and(|v| v.is_finite() && v >= 0.0),
        _ => false,
    }
}

/// `facts` without anything the allow-list of `kind` does not name, and with every value cleaned:
///
/// - a project's `variables` keep each entry's `name` and `secret_like` only (a provider that
///   answers a value, or anything else, loses it);
/// - every text, at any depth, loses what looks like a credential: the user-info part of URLs,
///   the values of `NAME=value` words and options whose name looks like a secret
///   (`ever_one_discovery_api::redact::command_line`), and any word that looks like a secret value
///   itself (a credential prefix, a long random-looking string: `looks::secret_value`), each
///   replaced by `***`. A snapshot source ID accepts only a positive decimal ID or a
///   canonical resource UUID, which the generic entropy filter would otherwise hide.
#[must_use]
pub fn keep_facts(kind: &str, facts: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let allowed = facts_of(kind);
    facts
        .into_iter()
        .filter(|(name, _)| allowed.contains(&name.as_str()))
        .filter(|(name, value)| kind != SNAPSHOT || snapshot_fact(name, value))
        .map(|(name, value)| {
            let value = if kind == SNAPSHOT && name == "source_id" {
                value
            } else if kind == PROJECT && name == "variables" {
                variables(value)
            } else {
                clean(value)
            };
            (name, value)
        })
        .collect()
}

/// A project's variables as names (and whether each looks like a secret), never values.
fn variables(value: Value) -> Value {
    let Value::Array(entries) = value else {
        return Value::Array(Vec::new());
    };
    let names = entries
        .into_iter()
        .filter_map(|entry| {
            let (name, secret_like) = match entry {
                Value::String(name) => (name, None),
                Value::Object(mut fields) => match fields.remove("name") {
                    Some(Value::String(name)) => {
                        (name, fields.get("secret_like").and_then(Value::as_bool))
                    }
                    _ => return None,
                },
                _ => return None,
            };
            let name: String = name.chars().take(MAX_VARIABLE_NAME).collect();
            let secret_like = secret_like.unwrap_or_else(|| looks_secret(&name));
            Some(serde_json::json!({ "name": name, "secret_like": secret_like }))
        })
        .collect();
    Value::Array(names)
}

/// `value` with every text cleaned of what looks like a credential.
fn clean(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(clean_text(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(clean).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(name, value)| (name, clean(value)))
                .collect(),
        ),
        other => other,
    }
}

/// One text without credentials (see [`keep_facts`]). A single word keeps its exact form unless
/// it looks like a secret.
fn clean_text(text: &str) -> String {
    let removed = ever_one_discovery_api::redact::REMOVED;
    let masked = |word: &str| {
        if ever_one_secrets_api::looks::secret_value(word).is_some() {
            removed.to_owned()
        } else {
            word.to_owned()
        }
    };
    if text.split_whitespace().count() <= 1 {
        let word = ever_one_discovery_api::redact::url(text);
        return masked(&word);
    }
    ever_one_discovery_api::redact::command_line(text)
        .split(' ')
        .map(|word| match word.split_once('=') {
            Some((name, value)) if !value.is_empty() => {
                if ever_one_secrets_api::looks::secret_value(value).is_some() {
                    format!("{name}={removed}")
                } else {
                    word.to_owned()
                }
            }
            _ => masked(word),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Registers every account kind into `kinds`; answers how many were new.
#[allow(
    clippy::must_use_candidate,
    reason = "a provider registers and moves on; the count is for tests"
)]
pub fn register(kinds: &ItemKinds) -> usize {
    SPECS.iter().filter(|spec| kinds.register(**spec)).count()
}

/// The spec of the account kind `id`.
#[must_use]
pub fn spec(id: &str) -> Option<&'static KindSpec> {
    SPECS.iter().find(|spec| spec.id == id)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_discovery_api::ItemKinds;
    use ever_one_discovery_api::kinds::valid_kind;
    use serde_json::json;

    use super::{ALL, DATABASE, SERVER, SPECS, facts_of, keep_facts, register, spec};

    #[test]
    fn snapshot_facts_are_typed_and_have_explicit_units_and_timezone() {
        let kept = keep_facts(
            super::SNAPSHOT,
            serde_json::from_value(json!({
                "source_kind": "cloud.volume", "source_id":"89bcc42f-85cf-11e6-a004-000f53315871",
                "created_at":"2026-03-01T04:07:00.001+02:00", "expires_at":"2026-02-29T04:07:00Z",
                "size_gib":1.25, "size_gb":-2, "size_bytes":0.5, "min_disk_gb":20,
                "region":{"private":"x"}, "regions":["fra1", "https://example.test/"],
                "status":"do not copy", "arch": ["amd64"], "download_url":"https://example.test/"
            }))
            .unwrap(),
        );
        assert_eq!(
            json!(kept),
            json!({
                "source_kind": "cloud.volume", "source_id":"89bcc42f-85cf-11e6-a004-000f53315871",
                "created_at":"2026-03-01T04:07:00.001+02:00", "size_gib":1.25, "min_disk_gb":20
            })
        );
        assert!(!super::valid_snapshot_time("2026-03-01T04:07:00"));
        for id in [
            "0",
            "00",
            "secret",
            "89bcc42f-85cf-11e6-a004-000f53315871x",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert!(
                keep_facts(
                    super::SNAPSHOT,
                    BTreeMap::from([("source_id".into(), json!(id))])
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn account_kinds_are_well_formed_and_registered_once() {
        assert_eq!(SPECS.len(), 12);
        assert_eq!(ALL.len(), SPECS.len());
        for id in ALL {
            let spec = spec(id).unwrap();
            assert!(valid_kind(spec.id), "{id}");
            assert!(!spec.adoptable && spec.verbs.is_empty(), "{id}");
            assert!(!facts_of(id).is_empty(), "{id} has an allow-list");
            for fact in spec.summary {
                assert!(facts_of(id).contains(fact), "{id}: summary {fact}");
            }
        }
        let kinds = ItemKinds::new();
        assert_eq!(register(&kinds), SPECS.len());
        assert_eq!(
            register(&kinds),
            0,
            "a second provider's registration is harmless"
        );
        assert_eq!(kinds.get(SERVER).unwrap().plural, "Servers");
        assert!(kinds.get("container").is_some(), "the built-in kinds stay");
    }

    #[test]
    fn a_fact_outside_the_allow_list_is_dropped() {
        let facts: BTreeMap<String, serde_json::Value> = [
            ("engine", json!("pg")),
            ("connection", json!("postgres://u:SENTINEL-H60-pw@db/x")),
            ("password", json!("SENTINEL-H60-pw")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let kept = keep_facts(DATABASE, facts.clone());
        assert!(!kept.contains_key("connection") && !kept.contains_key("password"));
        // Control: an allowed fact stays.
        assert_eq!(kept.get("engine"), Some(&json!("pg")));
        // A kind that is not an account kind keeps nothing.
        assert!(keep_facts("container", facts).is_empty());
    }

    /// The allow-list checks values too: a provider that leaks a value into an allowed fact loses
    /// it (control: the names and the harmless words stay).
    #[test]
    fn values_that_look_like_credentials_are_cut_from_allowed_facts() {
        let facts: BTreeMap<String, serde_json::Value> = [
            (
                "variables",
                json!([
                    { "name": "API_TOKEN", "secret_like": true, "value": "SENTINEL-H60-LEAK-1" },
                    { "name": "NODE_ENV", "value": "production" },
                    "PLAIN_NAME",
                    { "value": "SENTINEL-H60-LEAK-2" }
                ]),
            ),
            ("start", json!("API_TOKEN=SENTINEL-H60-LEAK-3 npm start")),
            (
                "build",
                json!("curl https://ci:SENTINEL-H60-LEAK-4@ci.example.test/x && make"),
            ),
            ("runtime", json!("ghp_SENTINELH60LEAK5abcdefghijklmnop")),
            ("framework", json!("nextjs")),
            (
                "last_deploy",
                json!({ "state": "ready", "commit": "abc1234",
                                     "note": "--password SENTINEL-H60-LEAK-6" }),
            ),
            ("domains", json!(["shop.example.test"])),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let kept = keep_facts(super::PROJECT, facts);
        let text = serde_json::to_string(&kept).unwrap();
        assert!(!text.contains("SENTINEL"), "{text}");
        assert!(
            !text.contains("production"),
            "a variable's value is never kept: {text}"
        );
        // Controls: names, shapes and harmless words stay.
        assert_eq!(
            kept["variables"],
            json!([
                { "name": "API_TOKEN", "secret_like": true },
                { "name": "NODE_ENV", "secret_like": false },
                { "name": "PLAIN_NAME", "secret_like": false }
            ])
        );
        assert_eq!(kept["start"], json!("API_TOKEN=*** npm start"));
        assert_eq!(
            kept["build"],
            json!("curl https://***@ci.example.test/x && make")
        );
        assert_eq!(kept["runtime"], json!("***"));
        assert_eq!(kept["framework"], json!("nextjs"));
        assert_eq!(kept["last_deploy"]["commit"], json!("abc1234"));
        assert_eq!(kept["domains"], json!(["shop.example.test"]));
    }
}
