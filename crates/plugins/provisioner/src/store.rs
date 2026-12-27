//! The provisioner's tables (`p_provisioner`): tenants, quotas, target policies, idempotency.
//! Every query is scoped by `caller`: tenant ids are the caller's own (PS §2A.1).

use std::str::FromStr as _;

use ever_one_platform_api::provisioner::{QuotaUsage, TargetPolicy, TenantQuotaView};
use rust_decimal::Decimal;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

/// A new tenant's quota (`provisioner.default_quota`; PS §9.2, Q-NEW-P14).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaDefaults {
    /// Machines.
    #[serde(default = "ten")]
    pub max_machines: u32,
    /// Running machines.
    #[serde(default = "eight")]
    pub max_running: u32,
    /// vCPU.
    #[serde(default = "forty")]
    pub max_vcpu: u32,
    /// Concurrent provisioning jobs.
    #[serde(default = "three")]
    pub max_concurrent_provisioning: u32,
}

const fn ten() -> u32 {
    10
}
const fn eight() -> u32 {
    8
}
const fn forty() -> u32 {
    40
}
const fn three() -> u32 {
    3
}

impl Default for QuotaDefaults {
    fn default() -> Self {
        Self {
            max_machines: ten(),
            max_running: eight(),
            max_vcpu: forty(),
            max_concurrent_provisioning: three(),
        }
    }
}

/// A quota as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuotaRow {
    /// Machines.
    pub(crate) max_machines: u32,
    /// Running machines.
    pub(crate) max_running: u32,
    /// vCPU.
    pub(crate) max_vcpu: u32,
    /// Concurrent provisioning jobs.
    pub(crate) max_concurrent_provisioning: u32,
    /// Monthly spend cap.
    pub(crate) max_machine_eur_month: Option<Decimal>,
    /// Direct SSH.
    pub(crate) direct_ssh: bool,
    /// Version.
    pub(crate) version: u64,
    /// When.
    pub(crate) updated_at: OffsetDateTime,
}

impl QuotaRow {
    /// The view, with the tenant's current use (counted from its machines, spec 015 decision 21).
    pub(crate) fn view(&self, tenant_id: &str, used: QuotaUsage) -> TenantQuotaView {
        TenantQuotaView {
            tenant_id: tenant_id.to_owned(),
            max_machines: self.max_machines,
            max_running: self.max_running,
            max_vcpu: self.max_vcpu,
            max_concurrent_provisioning: self.max_concurrent_provisioning,
            max_machine_eur_month: self.max_machine_eur_month,
            direct_ssh: self.direct_ssh,
            used,
            version: self.version,
            updated_at: self.updated_at,
        }
    }
}

fn to_i32(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn from_i32(value: i32) -> u32 {
    u32::try_from(value).unwrap_or_default()
}

/// Whether the caller has this tenant.
pub(crate) async fn tenant_exists(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
) -> sqlx::Result<bool> {
    sqlx::query("SELECT 1 FROM p_provisioner.tenants WHERE caller = $1 AND tenant_id = $2")
        .bind(caller)
        .bind(tenant)
        .fetch_optional(conn)
        .await
        .map(|row| row.is_some())
}

/// Locks the caller's tenant row for this transaction; `false` when there is no such tenant.
/// Every write to a tenant's quota or policies takes it first, so two writes to one tenant
/// serialise and a `version` precondition is checked against the committed row (PS §2B).
pub(crate) async fn lock_tenant(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
) -> sqlx::Result<bool> {
    sqlx::query(
        "SELECT 1 FROM p_provisioner.tenants WHERE caller = $1 AND tenant_id = $2 FOR UPDATE",
    )
    .bind(caller)
    .bind(tenant)
    .fetch_optional(conn)
    .await
    .map(|row| row.is_some())
}

/// Creates the tenant with the default quota if it does not exist; `true` when it was created.
pub(crate) async fn ensure_tenant(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    defaults: &QuotaDefaults,
) -> sqlx::Result<bool> {
    let created = sqlx::query(
        "INSERT INTO p_provisioner.tenants (caller, tenant_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(caller)
    .bind(tenant)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        == 1;
    if created {
        sqlx::query(
            "INSERT INTO p_provisioner.tenant_quotas (caller, tenant_id, max_machines, max_running, max_vcpu,
                 max_concurrent_provisioning, max_machine_eur_month, direct_ssh, version)
             VALUES ($1, $2, $3, $4, $5, $6, NULL, false, 1)",
        )
        .bind(caller)
        .bind(tenant)
        .bind(to_i32(defaults.max_machines))
        .bind(to_i32(defaults.max_running))
        .bind(to_i32(defaults.max_vcpu))
        .bind(to_i32(defaults.max_concurrent_provisioning))
        .execute(&mut *conn)
        .await?;
    }
    Ok(created)
}

/// The tenant's quota.
pub(crate) async fn quota(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
) -> sqlx::Result<Option<QuotaRow>> {
    let row = sqlx::query(
        "SELECT max_machines, max_running, max_vcpu, max_concurrent_provisioning,
                max_machine_eur_month::text AS cap, direct_ssh, version, updated_at
           FROM p_provisioner.tenant_quotas WHERE caller = $1 AND tenant_id = $2",
    )
    .bind(caller)
    .bind(tenant)
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        let cap: Option<String> = row.try_get("cap")?;
        Ok(QuotaRow {
            max_machines: from_i32(row.try_get("max_machines")?),
            max_running: from_i32(row.try_get("max_running")?),
            max_vcpu: from_i32(row.try_get("max_vcpu")?),
            max_concurrent_provisioning: from_i32(row.try_get("max_concurrent_provisioning")?),
            max_machine_eur_month: cap.and_then(|c| Decimal::from_str(&c).ok()),
            direct_ssh: row.try_get("direct_ssh")?,
            version: u64::try_from(row.try_get::<i64, _>("version")?).unwrap_or_default(),
            updated_at: row.try_get("updated_at")?,
        })
    })
    .transpose()
}

/// Replaces the tenant's quota and bumps its version.
pub(crate) async fn put_quota(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    quota: &QuotaRow,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE p_provisioner.tenant_quotas
            SET max_machines = $3, max_running = $4, max_vcpu = $5, max_concurrent_provisioning = $6,
                max_machine_eur_month = $7::numeric, direct_ssh = $8, version = version + 1, updated_at = now()
          WHERE caller = $1 AND tenant_id = $2",
    )
    .bind(caller)
    .bind(tenant)
    .bind(to_i32(quota.max_machines))
    .bind(to_i32(quota.max_running))
    .bind(to_i32(quota.max_vcpu))
    .bind(to_i32(quota.max_concurrent_provisioning))
    .bind(quota.max_machine_eur_month.map(|d| d.to_string()))
    .bind(quota.direct_ssh)
    .execute(conn)
    .await
    .map(|_| ())
}

/// A stored policy, its version and when it changed (`client = ""` = the tenant layer).
pub(crate) async fn policy(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    client: &str,
) -> sqlx::Result<Option<(TargetPolicy, u64, OffsetDateTime)>> {
    let row = sqlx::query(
        "SELECT policy, version, updated_at FROM p_provisioner.target_policies
          WHERE caller = $1 AND tenant_id = $2 AND client_id = $3",
    )
    .bind(caller)
    .bind(tenant)
    .bind(client)
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        let value: serde_json::Value = row.try_get("policy")?;
        let policy: TargetPolicy =
            serde_json::from_value(value).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        let version = u64::try_from(row.try_get::<i64, _>("version")?).unwrap_or_default();
        Ok((policy, version, row.try_get("updated_at")?))
    })
    .transpose()
}

/// Writes a policy layer; returns the new version.
pub(crate) async fn put_policy(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    client: &str,
    policy: &TargetPolicy,
) -> sqlx::Result<u64> {
    let mut stored = policy.clone();
    stored.version = None;
    let value = serde_json::to_value(&stored).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let version: i64 = sqlx::query_scalar(
        "INSERT INTO p_provisioner.target_policies (caller, tenant_id, client_id, policy, version)
         VALUES ($1, $2, $3, $4, 1)
         ON CONFLICT (caller, tenant_id, client_id)
         DO UPDATE SET policy = EXCLUDED.policy, version = p_provisioner.target_policies.version + 1,
                       updated_at = now()
         RETURNING version",
    )
    .bind(caller)
    .bind(tenant)
    .bind(client)
    .bind(value)
    .fetch_one(conn)
    .await?;
    Ok(u64::try_from(version).unwrap_or_default())
}

/// A stored idempotent outcome.
pub(crate) struct Stored {
    /// The request hash it answered.
    pub(crate) request_hash: String,
    /// Its status.
    pub(crate) status: u16,
    /// Its body.
    pub(crate) response: serde_json::Value,
}

/// The stored outcome of `(caller, key)`.
pub(crate) async fn idempotency(
    conn: &mut PgConnection,
    caller: &str,
    key: &str,
) -> sqlx::Result<Option<Stored>> {
    let row = sqlx::query(
        "SELECT request_hash, status, response FROM p_provisioner.idempotency
          WHERE caller = $1 AND key = $2 AND created_at > now() - interval '30 days'",
    )
    .bind(caller)
    .bind(key)
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        Ok(Stored {
            request_hash: row.try_get("request_hash")?,
            status: u16::try_from(row.try_get::<i16, _>("status")?).unwrap_or(500),
            response: row.try_get("response")?,
        })
    })
    .transpose()
}

/// Stores an outcome (replacing an expired one).
pub(crate) async fn remember(
    conn: &mut PgConnection,
    caller: &str,
    key: &str,
    request_hash: &str,
    status: u16,
    response: &serde_json::Value,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO p_provisioner.idempotency (caller, key, request_hash, status, response)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (caller, key) DO UPDATE
           SET request_hash = EXCLUDED.request_hash, status = EXCLUDED.status,
               response = EXCLUDED.response, created_at = now()",
    )
    .bind(caller)
    .bind(key)
    .bind(request_hash)
    .bind(i16::try_from(status).unwrap_or(500))
    .bind(response)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Deletes outcomes older than 30 days.
pub(crate) async fn prune(conn: &mut PgConnection) -> sqlx::Result<u64> {
    sqlx::query(
        "DELETE FROM p_provisioner.idempotency WHERE created_at < now() - interval '30 days'",
    )
    .execute(conn)
    .await
    .map(|r| r.rows_affected())
}
