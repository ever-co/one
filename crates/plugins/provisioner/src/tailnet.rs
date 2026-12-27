//! The tailnet policy (provisioning spec §6.1–§6.2; spec 015 decision 25): `deploy/tailscale/policy.hujson`
//! is generated from `deploy/tailscale/providers.json` — the fixed groups, tag owners, ACLs, SSH rules and
//! tests of PS §6.2 plus one block per tenant (its tag, and for tenants with direct SSH its operators'
//! group, ACL and `check` SSH rule) and the cross-tenant isolation tests. Pure: no tailnet is touched;
//! applying the policy is an operator action.

use serde::Deserialize;
use serde_json::{Map, Value, json};

/// `deploy/tailscale/providers.json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Providers {
    /// `group:sec-admins` (break-glass `ever-ops`).
    pub sec_admins: Vec<String>,
    /// `group:ever-ops-admins` (owners of Ever Ops' tags).
    pub ever_ops_admins: Vec<String>,
    /// One entry per tenant (Ever Ops provider).
    pub tenants: Vec<Tenant>,
}

/// One tenant of the tailnet policy.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tenant {
    /// `short10` of the tenant id (PS §1): its tag is `tag:ai-p-<short10>`.
    pub short10: String,
    /// Whether its operators get direct Tailscale SSH (default `false`).
    #[serde(default)]
    pub direct_ssh: bool,
    /// Its operators' e-mails (only with `direct_ssh`).
    #[serde(default)]
    pub operators: Vec<String>,
    /// A note for reviewers (never a customer name).
    #[serde(default)]
    pub note: Option<String>,
}

fn valid_short10(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 10
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

impl Providers {
    /// The checks the policy CI also runs: ids are `short10`s, unique, operators only with direct SSH.
    ///
    /// # Errors
    /// What is wrong.
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for t in &self.tenants {
            if !valid_short10(&t.short10) {
                return Err(format!(
                    "tenant `{}`: short10 is [a-z0-9]{{1,10}}",
                    t.short10
                ));
            }
            if !seen.insert(&t.short10) {
                return Err(format!("tenant `{}` is listed twice", t.short10));
            }
            if !t.direct_ssh && !t.operators.is_empty() {
                return Err(format!(
                    "tenant `{}`: operators are listed only with direct_ssh",
                    t.short10
                ));
            }
            if t.direct_ssh && t.operators.is_empty() {
                return Err(format!(
                    "tenant `{}`: direct_ssh without operators",
                    t.short10
                ));
            }
        }
        Ok(())
    }
}

fn acl(src: &[&str], dst: &[&str]) -> Value {
    json!({ "action": "accept", "src": src, "dst": dst })
}

/// The policy document (PS §6.2) for `providers`.
#[must_use]
pub fn policy(providers: &Providers) -> Value {
    let mut groups = Map::new();
    groups.insert("group:sec-admins".into(), json!(providers.sec_admins));
    groups.insert(
        "group:ever-ops-admins".into(),
        json!(providers.ever_ops_admins),
    );
    let mut owners = Map::new();
    owners.insert("tag:agent-instance".into(), json!(["tag:provisioner"]));
    for t in &providers.tenants {
        owners.insert(
            format!("tag:ai-p-{}", t.short10),
            json!(["tag:provisioner"]),
        );
        if t.direct_ssh {
            groups.insert(format!("group:ops-p-{}", t.short10), json!(t.operators));
        }
    }
    for (tag, owner) in [
        (
            "tag:quarantine",
            json!(["tag:provisioner", "group:sec-admins"]),
        ),
        ("tag:session-broker", json!(["group:ever-ops-admins"])),
        ("tag:runtime-api", json!(["group:ever-ops-admins"])),
        ("tag:gateway", json!(["group:ever-ops-admins"])),
        ("tag:ever-ops", json!(["group:ever-ops-admins"])),
        ("tag:provisioner-api", json!(["group:sec-admins"])),
        ("tag:inference-gateway", json!(["group:sec-admins"])),
        ("tag:platform", json!(["group:sec-admins"])),
        ("tag:monitoring", json!(["group:sec-admins"])),
        ("tag:ssh-recorder", json!(["group:sec-admins"])),
        ("tag:provisioner", json!(["group:sec-admins"])),
    ] {
        owners.insert(tag.into(), owner);
    }
    let mut acls = vec![
        acl(&["tag:agent-instance"], &["tag:runtime-api:443"]),
        acl(&["tag:agent-instance"], &["tag:gateway:443"]),
        acl(&["tag:agent-instance"], &["tag:inference-gateway:443"]),
        acl(&["tag:agent-instance"], &["tag:platform:443,3100"]),
        acl(
            &["tag:ever-ops"],
            &["tag:provisioner-api:443", "tag:inference-gateway:9443"],
        ),
        acl(&["tag:monitoring"], &["tag:agent-instance:9100,9469"]),
    ];
    let mut ssh = Vec::new();
    for t in providers.tenants.iter().filter(|t| t.direct_ssh) {
        let group = format!("group:ops-p-{}", t.short10);
        let tag = format!("tag:ai-p-{}", t.short10);
        acls.push(acl(&[&group], &[&format!("{tag}:22")]));
        ssh.push(json!({ "action": "check", "src": [group], "dst": [tag], "users": ["operator"], "checkPeriod": "12h",
                         "recorder": ["tag:ssh-recorder"], "enforceRecorder": true }));
    }
    acls.push(acl(&["tag:session-broker"], &["tag:agent-instance:22"]));
    acls.push(acl(
        &["group:sec-admins"],
        &["tag:agent-instance:22", "tag:quarantine:22"],
    ));
    acls.push(acl(
        &["tag:agent-instance", "tag:quarantine"],
        &["tag:ssh-recorder:80"],
    ));
    acls.push(acl(&["tag:quarantine"], &["tag:platform:3100"]));
    ssh.push(json!({ "action": "accept", "src": ["tag:session-broker"], "dst": ["tag:agent-instance"], "users": ["operator"],
                     "recorder": ["tag:ssh-recorder"], "enforceRecorder": true }));
    ssh.push(json!({ "action": "check", "src": ["group:sec-admins"], "dst": ["tag:agent-instance", "tag:quarantine"], "users": ["ever-ops"],
                     "checkPeriod": "1h", "recorder": ["tag:ssh-recorder"], "enforceRecorder": true }));
    let mut tests = vec![
        json!({ "src": "tag:agent-instance", "accept": ["tag:runtime-api:443", "tag:gateway:443", "tag:inference-gateway:443", "tag:platform:443"],
                "deny": ["tag:agent-instance:22", "tag:agent-instance:9469", "tag:session-broker:22", "tag:platform:5432", "tag:platform:8200",
                         "tag:provisioner-api:443", "tag:inference-gateway:9443", "tag:ever-ops:443"] }),
        json!({ "src": "tag:quarantine", "accept": ["tag:platform:3100"], "deny": ["tag:gateway:443", "tag:inference-gateway:443", "tag:platform:443", "tag:runtime-api:443"] }),
        json!({ "src": "tag:monitoring", "accept": ["tag:agent-instance:9100"], "deny": ["tag:agent-instance:22"] }),
        json!({ "src": "tag:session-broker", "accept": ["tag:agent-instance:22"], "deny": ["tag:inference-gateway:443", "tag:gateway:443", "tag:provisioner-api:443"] }),
        json!({ "src": "tag:ever-ops", "accept": ["tag:provisioner-api:443"], "deny": ["tag:agent-instance:22"] }),
    ];
    // Cross-tenant isolation: each direct-SSH tenant's first operator reaches its own machines only.
    for t in providers.tenants.iter().filter(|t| t.direct_ssh) {
        if let Some(op) = t.operators.first() {
            let mut deny: Vec<String> = providers
                .tenants
                .iter()
                .filter(|o| o.short10 != t.short10)
                .map(|o| format!("tag:ai-p-{}:22", o.short10))
                .collect();
            deny.push("tag:quarantine:22".into());
            tests.push(json!({ "src": op, "accept": [format!("tag:ai-p-{}:22", t.short10)], "deny": deny }));
        }
    }
    json!({ "groups": groups, "tagOwners": owners, "acls": acls, "ssh": ssh, "tests": tests })
}

/// `policy.hujson`: a header and the pretty-printed document (JSON is valid `HuJSON`).
#[must_use]
pub fn render(providers: &Providers) -> String {
    let body = serde_json::to_string_pretty(&policy(providers)).unwrap_or_default();
    format!(
        "// Ever One tailnet policy (provisioning spec §6.2). GENERATED from deploy/tailscale/providers.json by\n\
         // `ever-one platform tailscale-policy`: do not edit by hand. Review: group:sec-admins. Apply: the tailnet's admin.\n\
         // Tailscale denies by default: no instance reaches another instance, whatever its tenant.\n{body}\n"
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Providers, render};

    fn repo(path: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join(path)
    }

    fn providers() -> Providers {
        let bytes = std::fs::read(repo("deploy/tailscale/providers.json")).expect("providers.json");
        serde_json::from_slice(&bytes).expect("providers.json parses")
    }

    /// Spec 015 A4-9: the checked-in policy is the generator's output (`UPDATE_GOLDEN=1` rewrites it).
    #[test]
    fn the_checked_in_policy_is_generated() {
        let p = providers();
        p.validate().expect("providers.json is valid");
        let want = render(&p);
        let path = repo("deploy/tailscale/policy.hujson");
        if std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1") {
            std::fs::write(&path, &want).expect("write policy.hujson");
        }
        let have = std::fs::read_to_string(&path)
            .expect("policy.hujson")
            .replace("\r\n", "\n");
        assert_eq!(
            have, want,
            "deploy/tailscale/policy.hujson is stale: UPDATE_GOLDEN=1 cargo test -p ever-one-plugin-provisioner tailnet"
        );
    }

    #[test]
    fn every_tenant_gets_its_tag_and_direct_ssh_tenants_their_rules() {
        let p = providers();
        let doc = super::policy(&p);
        for t in &p.tenants {
            assert!(
                doc["tagOwners"]
                    .get(format!("tag:ai-p-{}", t.short10))
                    .is_some()
            );
            let group = format!("group:ops-p-{}", t.short10);
            assert_eq!(doc["groups"].get(&group).is_some(), t.direct_ssh);
            let has_check = doc["ssh"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| r["src"][0] == group.as_str() && r["action"] == "check");
            assert_eq!(has_check, t.direct_ssh);
        }
        assert!(
            doc["ssh"]
                .as_array()
                .is_some_and(|a| a.iter().all(|r| r["enforceRecorder"] == true)),
            "every session is recorded"
        );
        let instance_rules: Vec<_> = doc["acls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| {
                a["dst"].as_array().is_some_and(|d| {
                    d.iter().any(|x| {
                        x.as_str()
                            .is_some_and(|x| x.starts_with("tag:agent-instance"))
                    })
                })
            })
            .filter(|a| {
                a["src"]
                    .as_array()
                    .is_some_and(|s| s.iter().any(|x| x == "tag:agent-instance"))
            })
            .collect();
        assert!(
            instance_rules.is_empty(),
            "no instance reaches another instance"
        );
    }

    #[test]
    fn bad_providers_are_refused() {
        let bad = |v: serde_json::Value| {
            serde_json::from_value::<Providers>(v)
                .expect("shape")
                .validate()
                .is_err()
        };
        assert!(bad(
            serde_json::json!({ "sec_admins": [], "ever_ops_admins": [], "tenants": [{ "short10": "UPPER" }] })
        ));
        assert!(bad(
            serde_json::json!({ "sec_admins": [], "ever_ops_admins": [], "tenants": [{ "short10": "a", "operators": ["x@y"] }] })
        ));
        assert!(bad(
            serde_json::json!({ "sec_admins": [], "ever_ops_admins": [], "tenants": [{ "short10": "a" }, { "short10": "a" }] })
        ));
    }
}
