//! The static per-tenant target policy file (spec 015 decision 23). The installation owns it: the
//! provisioner validates it like an API write (a bad file fails the boot by name), reconciles it
//! into the same tables the API uses at boot (audited with the subject `static-policy-file`, a
//! version bump only on a change), and marks the layers it names config-managed, so the API's `PUT`
//! of those layers answers `409 conflict {reason: config_managed}`.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_audit::Entry;
use ever_one_core::Principal;
use ever_one_db::PgPool;
use ever_one_platform_api::caller::valid_caller_name;
use ever_one_platform_api::ids::valid_id;
use ever_one_platform_api::policy::{known_residencies, validate_policy};
use ever_one_platform_api::provisioner::{TargetPolicy, TenantQuota};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgConnection;

use crate::Settings;
use crate::store::{self, QuotaRow};

/// One tenant of the file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticPolicy {
    /// The caller whose tenant this is (it must be registered).
    pub caller: String,
    /// The tenant.
    pub tenant_id: String,
    /// Its quota (config-managed when present).
    #[serde(default)]
    pub quota: Option<TenantQuota>,
    /// Its tenant-layer target policy (config-managed when present).
    #[serde(default)]
    pub policy: Option<TargetPolicy>,
    /// Client layers (each config-managed).
    #[serde(default)]
    pub clients: BTreeMap<String, TargetPolicy>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FileShape {
    List(Vec<StaticPolicy>),
    Doc {
        #[serde(default)]
        tenants: Vec<StaticPolicy>,
    },
}

/// The inline entries plus the file's.
///
/// # Errors
/// The file cannot be read or parsed.
pub(crate) fn load(settings: &Settings) -> Result<Vec<StaticPolicy>, String> {
    let mut entries = settings.static_policies.clone();
    if let Some(path) = &settings.static_policy_file {
        let bytes = std::fs::read(path).map_err(|e| format!("static_policy_file `{path}`: {e}"))?;
        let parsed: FileShape = serde_json::from_slice(&bytes)
            .map_err(|e| format!("static_policy_file `{path}`: {e}"))?;
        entries.extend(match parsed {
            FileShape::List(list) => list,
            FileShape::Doc { tenants } => tenants,
        });
    }
    Ok(entries)
}

/// The rules an API write would apply, for every entry.
///
/// # Errors
/// What is wrong, naming the entry.
pub(crate) fn validate(settings: &Settings, entries: &[StaticPolicy]) -> Result<(), String> {
    let residencies = known_residencies(&settings.platform_targets);
    let mut seen = BTreeSet::new();
    for e in entries {
        let at = format!("static policy {}/{}", e.caller, e.tenant_id);
        if !valid_caller_name(&e.caller) || !settings.callers.contains_key(&e.caller) {
            return Err(format!(
                "{at}: caller `{}` is not registered in provisioner.callers",
                e.caller
            ));
        }
        if !valid_id(&e.tenant_id) {
            return Err(format!("{at}: tenant_id must match [A-Za-z0-9._-]{{1,64}}"));
        }
        if !seen.insert((e.caller.clone(), e.tenant_id.clone())) {
            return Err(format!("{at}: listed twice"));
        }
        if let Some(q) = &e.quota {
            q.validate().map_err(|m| format!("{at}: quota: {m}"))?;
        }
        if let Some(p) = &e.policy {
            validate_policy(p, &residencies).map_err(|m| format!("{at}: policy: {m}"))?;
        }
        for (client, p) in &e.clients {
            if !valid_id(client) {
                return Err(format!("{at}: client `{client}` is not a valid id"));
            }
            validate_policy(p, &residencies).map_err(|m| format!("{at}: client {client}: {m}"))?;
        }
        if e.quota.is_none() && e.policy.is_none() && e.clients.is_empty() {
            return Err(format!("{at}: names nothing to manage"));
        }
    }
    Ok(())
}

async fn audit(
    conn: &mut PgConnection,
    action: &str,
    caller: &str,
    tenant: &str,
    change: serde_json::Value,
) -> Result<(), String> {
    let entry = Entry::new(&Principal::System, action)
        .target(format!("{caller}/{tenant}"))
        .data(json!({ "caller": caller, "tenant_id": tenant, "subject": "static-policy-file", "change": change }));
    ever_one_audit::record(conn, &entry)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn same_policy(stored: &TargetPolicy, wanted: &TargetPolicy) -> bool {
    let mut a = stored.clone();
    let mut b = wanted.clone();
    a.version = None;
    b.version = None;
    serde_json::to_value(&a).ok() == serde_json::to_value(&b).ok()
}

/// Writes every entry into the tables (only what changed) and records the config-managed layers.
///
/// # Errors
/// A database error.
pub(crate) async fn reconcile(
    pool: &PgPool,
    settings: &Settings,
    entries: &[StaticPolicy],
) -> Result<(), String> {
    let e = |e: sqlx::Error| e.to_string();
    let mut tx = pool.begin().await.map_err(e)?;
    let mut layers = Vec::new();
    for entry in entries {
        let (caller, tenant) = (entry.caller.as_str(), entry.tenant_id.as_str());
        store::ensure_tenant(&mut tx, caller, tenant, &settings.default_quota)
            .await
            .map_err(e)?;
        store::lock_tenant(&mut tx, caller, tenant)
            .await
            .map_err(e)?;
        if let Some(q) = &entry.quota {
            layers.push((caller.to_owned(), tenant.to_owned(), "quota".to_owned()));
            let d = &settings.default_quota;
            if let Some(current) = store::quota(&mut tx, caller, tenant).await.map_err(e)? {
                let wanted = QuotaRow {
                    max_machines: q.max_machines.unwrap_or(d.max_machines),
                    max_running: q.max_running.unwrap_or(d.max_running),
                    max_vcpu: q.max_vcpu.unwrap_or(d.max_vcpu),
                    max_concurrent_provisioning: q
                        .max_concurrent_provisioning
                        .unwrap_or(d.max_concurrent_provisioning),
                    max_machine_eur_month: q.max_machine_eur_month,
                    direct_ssh: q.direct_ssh.unwrap_or(false),
                    version: current.version,
                    updated_at: current.updated_at,
                };
                if wanted != current {
                    store::put_quota(&mut tx, caller, tenant, &wanted)
                        .await
                        .map_err(e)?;
                    audit(
                        &mut tx,
                        "provisioner.quota_set",
                        caller,
                        tenant,
                        json!({ "from": "static_policy_file" }),
                    )
                    .await?;
                }
            }
        }
        let mut write = |client: Option<&String>, p: &TargetPolicy| {
            layers.push((
                caller.to_owned(),
                tenant.to_owned(),
                client.map_or_else(|| "tenant".to_owned(), |c| format!("client:{c}")),
            ));
            (client.cloned(), p.clone())
        };
        let mut wanted: Vec<(Option<String>, TargetPolicy)> = Vec::new();
        if let Some(p) = &entry.policy {
            wanted.push(write(None, p));
        }
        for (client, p) in &entry.clients {
            wanted.push(write(Some(client), p));
        }
        for (client, p) in wanted {
            let scope = client.clone().unwrap_or_default();
            let stored = store::policy(&mut tx, caller, tenant, &scope)
                .await
                .map_err(e)?;
            if stored.as_ref().is_none_or(|(s, _, _)| !same_policy(s, &p)) {
                let version = store::put_policy(&mut tx, caller, tenant, &scope, &p)
                    .await
                    .map_err(e)?;
                audit(&mut tx, "provisioner.policy_set", caller, tenant, json!({ "client_id": client, "version": version, "from": "static_policy_file" })).await?;
            }
        }
    }
    let callers: Vec<String> = settings.callers.keys().cloned().collect();
    crate::mstore::set_config_managed(&mut tx, &callers, &layers)
        .await
        .map_err(e)?;
    tx.commit().await.map_err(e)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{StaticPolicy, validate};
    use crate::Settings;

    fn settings() -> Settings {
        Settings::parse(&json!({
            "callers": { "ever-one-ops": {} },
            "platform_targets": [{ "target_id": "hetzner-eu", "backend": "hetzner", "residency_codes": ["eu"], "cost_model": { "kind": "provider_pricing" } }]
        }))
        .expect("settings")
    }

    fn entry(v: serde_json::Value) -> StaticPolicy {
        serde_json::from_value(v).expect("entry")
    }

    #[test]
    fn entries_are_validated_like_api_writes() {
        let s = settings();
        let good = entry(
            json!({ "caller": "ever-one-ops", "tenant_id": "tenant-1", "quota": { "max_machines": 50 },
            "policy": { "allowed_backends": ["hetzner"], "default_backend": "hetzner" } }),
        );
        assert!(validate(&s, std::slice::from_ref(&good)).is_ok());
        assert!(
            validate(&s, &[good.clone(), good])
                .unwrap_err()
                .contains("listed twice")
        );
        let stranger = entry(json!({ "caller": "nobody", "tenant_id": "t", "quota": {} }));
        assert!(
            validate(&s, &[stranger])
                .unwrap_err()
                .contains("not registered")
        );
        let bad = entry(
            json!({ "caller": "ever-one-ops", "tenant_id": "t", "policy": { "allowed_backends": ["nodes"] } }),
        );
        assert!(validate(&s, &[bad]).is_err(), "Q-NEW-P17: nodes refused");
        let empty = entry(json!({ "caller": "ever-one-ops", "tenant_id": "t" }));
        assert!(validate(&s, &[empty]).is_err());
        assert!(
            serde_json::from_value::<StaticPolicy>(
                json!({ "caller": "x", "tenant_id": "t", "extra": 1 })
            )
            .is_err()
        );
    }

    #[test]
    fn a_bad_file_fails_the_boot() {
        let s = Settings::parse(
            &json!({ "callers": { "ever-one-ops": {} }, "static_policy_file": "/nonexistent/policies.json" }),
        );
        assert!(s.is_err());
    }
}
