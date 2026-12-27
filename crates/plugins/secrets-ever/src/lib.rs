//! `secrets-ever` — secret values envelope-encrypted in Postgres (spec 001 D5, the default
//! backend).
//!
//! Every value gets its own data key: the value is sealed with that key, and the key is sealed
//! with the platform's key ring (`ONE_SEAL_KEYS`). Both seals are bound to the value's address
//! (`workspace/scope/environment/name`), so a row copied to another address does not open, and
//! rotating the ring re-wraps keys without touching values.
//!
//! **Versions** (spec 030 / H09 decision 20): every write gets the next version, and every
//! version is also kept in `secret_versions` (the same envelope, its AAD also binding
//! `@<version>`), so a release pins `(address, version)` and a rollback reads that version back.
//! The `secrets-ever.versions_prune` schedule keeps the newest 10 versions of each value, for 30
//! days (the current one always); past that a pinned read finds nothing and the caller uses the
//! current value.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, PgPool};
use ever_one_plugin_api::{
    Capability, JobHandler, JobOutcome, Migration, MigrationSet, Plugin, PluginContext, PluginId,
    PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_secrets_api::{
    MAX_VALUE_BYTES, SecretMeta, SecretTarget, SecretValue, SecretsBackend, SecretsBackends,
    SecretsError, VersionFound, VersionRead,
};
use sqlx::{PgConnection, Row};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("secrets-ever"),
    name: "Ever One secrets",
    version: "0.1.0",
    description: "Secret values envelope-encrypted in Postgres (the default backend).",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::SecretsRead,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_100_000,
        name: "values",
        sql: include_str!("../migrations/20261021100000_values.sql"),
    },
    Migration {
        version: 20_261_107_210_000,
        name: "versions",
        sql: include_str!("../migrations/20261107210000_versions.sql"),
    },
];

/// The backend.
#[derive(Clone)]
pub struct EverSecrets {
    pool: PgPool,
    sealer: Arc<Sealer>,
}

fn pg(e: sqlx::Error) -> SecretsError {
    SecretsError::Other(OneError::from(DbError::sql(e)))
}

#[allow(clippy::needless_pass_by_value, reason = "used as a map_err adapter")]
fn crypto(e: ever_one_crypto::CryptoError) -> SecretsError {
    SecretsError::Other(OneError::Internal(format!("secrets-ever: {e}")))
}

/// A project id, `_team`, or a hosting variable's own slot (`var_<id>`, spec H09).
fn scope_of(target: &SecretTarget) -> String {
    target.scope().to_owned()
}

fn aad(target: &SecretTarget, environment: &str, name: &str) -> String {
    format!(
        "secrets-ever:{}/{}/{environment}/{name}",
        target.workspace,
        scope_of(target)
    )
}

/// The AAD of one kept version (also `sealed_columns()`).
fn version_aad(target: &SecretTarget, environment: &str, name: &str, version: i64) -> String {
    format!("{}@{version}", aad(target, environment, name))
}

/// How many versions of each value are kept, and for how long (spec 030 Q-H09-3).
const KEEP_VERSIONS: i64 = 10;
const KEEP_DAYS: i32 = 30;

/// The prune job's kind.
pub const PRUNE_JOB: &str = "secrets-ever.versions_prune";

async fn insert_version(
    conn: &mut PgConnection,
    target: &SecretTarget,
    environment: &str,
    name: &str,
    version: i64,
    sealed: &(String, String),
) -> Result<(), SecretsError> {
    sqlx::query(
        "INSERT INTO p_secrets_ever.secret_versions
            (workspace_id, scope, environment, name, version, sealed_key, sealed_value)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (workspace_id, scope, environment, name, version) DO NOTHING",
    )
    .bind(target.workspace.to_string())
    .bind(scope_of(target))
    .bind(environment)
    .bind(name)
    .bind(version)
    .bind(&sealed.0)
    .bind(&sealed.1)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Seals `value` under a fresh data key, and the data key under `ring`; both bound to `aad`.
fn seal(ring: &Sealer, aad: &str, value: &SecretValue) -> Result<(String, String), SecretsError> {
    let dek = ever_one_crypto::generate_key_spec("dek").map_err(crypto)?;
    let data_sealer = Sealer::from_spec(&dek).map_err(crypto)?;
    let sealed_value = data_sealer.seal_str(value.expose(), aad).map_err(crypto)?;
    let sealed_key = ring.seal_str(&dek, aad).map_err(crypto)?;
    Ok((sealed_key, sealed_value))
}

/// One column of [`SecretsBackend::resolve_versions`]'s query: `of` each read at `at`.
fn column(reads: &[VersionRead], at: &[usize], of: impl Fn(&VersionRead) -> String) -> Vec<String> {
    at.iter().map(|i| of(&reads[*i])).collect()
}

/// The reads' positions, as the query hands them back.
fn positions(at: &[usize]) -> Result<Vec<i32>, SecretsError> {
    at.iter()
        .map(|i| {
            i32::try_from(*i)
                .map_err(|_| SecretsError::Other(OneError::invalid("too many reads at once")))
        })
        .collect()
}

/// The position of the read a row answers, checked against the number of reads.
fn position(row: &sqlx::postgres::PgRow, reads: usize) -> Result<usize, SecretsError> {
    let at: i32 = row.try_get("at").map_err(pg)?;
    usize::try_from(at)
        .ok()
        .filter(|at| *at < reads)
        .ok_or_else(|| SecretsError::Other(OneError::internal("a read's position out of range")))
}

/// Opens what [`seal`] produced.
fn open(
    ring: &Sealer,
    aad: &str,
    sealed_key: &str,
    sealed_value: &str,
) -> Result<SecretValue, SecretsError> {
    let dek = ring.open_str(sealed_key, aad).map_err(crypto)?;
    let data_sealer = Sealer::from_spec(&dek).map_err(crypto)?;
    data_sealer
        .open_str(sealed_value, aad)
        .map(SecretValue::new)
        .map_err(crypto)
}

impl EverSecrets {
    /// A backend over `pool`, sealing with `sealer`.
    #[must_use]
    pub fn new(pool: PgPool, sealer: Arc<Sealer>) -> Self {
        Self { pool, sealer }
    }

    fn seal(&self, aad: &str, value: &SecretValue) -> Result<(String, String), SecretsError> {
        seal(&self.sealer, aad, value)
    }

    /// Writes a value as the next version of its address; the version it got. One transaction:
    /// the current row, and the kept copy of this version (and of a value written before versions
    /// existed, so a release that pinned it still reads it back).
    async fn write(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<i64, SecretsError> {
        if value.expose().len() > MAX_VALUE_BYTES {
            return Err(SecretsError::Other(OneError::invalid(
                "that value is too large (64 KiB at most)",
            )));
        }
        let workspace = target.workspace.to_string();
        let scope = scope_of(target);
        let mut tx = self.pool.begin().await.map_err(pg)?;
        // One writer per address at a time: two first writes would both take version 1.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(aad(target, environment, name))
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        let current = sqlx::query(
            "SELECT version, sealed_key, sealed_value FROM p_secrets_ever.secret_values
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = $4
             FOR UPDATE",
        )
        .bind(&workspace)
        .bind(&scope)
        .bind(environment)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        // Versions only grow, also across a delete: a pinned version never names another value.
        let kept_max: Option<i64> = sqlx::query_scalar(
            "SELECT max(version) FROM p_secrets_ever.secret_versions
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = $4",
        )
        .bind(&workspace)
        .bind(&scope)
        .bind(environment)
        .bind(name)
        .fetch_one(&mut *tx)
        .await
        .map_err(pg)?;
        let mut last = kept_max.unwrap_or(0);
        if let Some(row) = &current {
            let version: i64 = row.try_get("version").map_err(pg)?;
            if version > last {
                // Written before versions existed (or its copy was never kept): keep it now.
                let old = self.open(
                    &aad(target, environment, name),
                    &row.try_get::<String, _>("sealed_key").map_err(pg)?,
                    &row.try_get::<String, _>("sealed_value").map_err(pg)?,
                )?;
                let sealed = self.seal(&version_aad(target, environment, name, version), &old)?;
                insert_version(&mut tx, target, environment, name, version, &sealed).await?;
                last = version;
            }
        }
        let version = last + 1;
        let (sealed_key, sealed_value) = self.seal(&aad(target, environment, name), value)?;
        sqlx::query(
            "INSERT INTO p_secrets_ever.secret_values
                (workspace_id, scope, environment, name, sealed_key, sealed_value, version,
                 updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, now())
             ON CONFLICT (workspace_id, scope, environment, name)
             DO UPDATE SET sealed_key = EXCLUDED.sealed_key,
                           sealed_value = EXCLUDED.sealed_value,
                           version = EXCLUDED.version,
                           updated_at = now()",
        )
        .bind(&workspace)
        .bind(&scope)
        .bind(environment)
        .bind(name)
        .bind(sealed_key)
        .bind(sealed_value)
        .bind(version)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        let sealed = self.seal(&version_aad(target, environment, name, version), value)?;
        insert_version(&mut tx, target, environment, name, version, &sealed).await?;
        tx.commit().await.map_err(pg)?;
        Ok(version)
    }

    /// Removes kept versions past retention (decision 20): beyond the newest [`KEEP_VERSIONS`] of
    /// an address, or replaced more than [`KEEP_DAYS`] days ago; never the version a value has
    /// now. The days count from when the next version was written, not from the version's own
    /// writing: a value replaced yesterday after a year keeps its previous version for 30 days
    /// more, while releases still pin it. (The last version of a deleted value has no successor:
    /// its own age counts.)
    ///
    /// # Errors
    /// Storage failures.
    pub async fn prune(&self) -> Result<u64, SecretsError> {
        Ok(sqlx::query(
            "DELETE FROM p_secrets_ever.secret_versions v
              USING (SELECT workspace_id, scope, environment, name, version,
                            row_number() OVER (PARTITION BY workspace_id, scope, environment, name
                                               ORDER BY version DESC) AS newest,
                            lead(created_at) OVER (PARTITION BY workspace_id, scope, environment,
                                                                name
                                                   ORDER BY version) AS replaced_at
                       FROM p_secrets_ever.secret_versions) r
              WHERE v.workspace_id = r.workspace_id AND v.scope = r.scope
                AND v.environment = r.environment AND v.name = r.name AND v.version = r.version
                AND (r.newest > $1
                     OR coalesce(r.replaced_at, v.created_at) < now() - make_interval(days => $2))
                AND NOT EXISTS (
                    SELECT 1 FROM p_secrets_ever.secret_values c
                     WHERE c.workspace_id = v.workspace_id AND c.scope = v.scope
                       AND c.environment = v.environment AND c.name = v.name
                       AND c.version = v.version)",
        )
        .bind(KEEP_VERSIONS)
        .bind(KEEP_DAYS)
        .execute(&self.pool)
        .await
        .map_err(pg)?
        .rows_affected())
    }

    fn open(
        &self,
        aad: &str,
        sealed_key: &str,
        sealed_value: &str,
    ) -> Result<SecretValue, SecretsError> {
        open(&self.sealer, aad, sealed_key, sealed_value)
    }
}

#[async_trait]
impl SecretsBackend for EverSecrets {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::DEFAULT_BACKEND
    }

    fn readable(&self) -> bool {
        true
    }

    fn addresses_slots(&self) -> bool {
        true
    }

    /// `erase` deletes the value and every row of `secret_versions` kept for it.
    fn erases_versions(&self) -> bool {
        true
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        let rows = sqlx::query(
            "SELECT name, environment, updated_at FROM p_secrets_ever.secret_values
             WHERE workspace_id = $1 AND scope = $2 AND ($3::text IS NULL OR environment = $3)
             ORDER BY name, environment",
        )
        .bind(target.workspace.to_string())
        .bind(scope_of(target))
        .bind(environment)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)?;
        rows.iter()
            .map(|r| {
                Ok(SecretMeta {
                    name: r.try_get("name").map_err(pg)?,
                    environment: r.try_get("environment").map_err(pg)?,
                    readable: true,
                    updated_at: Some(r.try_get("updated_at").map_err(pg)?),
                })
            })
            .collect()
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        self.write(target, environment, name, value)
            .await
            .map(|_| ())
    }

    async fn set_versioned(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<Option<String>, SecretsError> {
        self.write(target, environment, name, value)
            .await
            .map(|version| Some(version.to_string()))
    }

    async fn current_version(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<Option<String>, SecretsError> {
        let version: Option<i64> = sqlx::query_scalar(
            "SELECT version FROM p_secrets_ever.secret_values
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = $4",
        )
        .bind(target.workspace.to_string())
        .bind(scope_of(target))
        .bind(environment)
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?;
        Ok(version.map(|v| v.to_string()))
    }

    async fn resolve_version(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<SecretValue>, SecretsError> {
        // A version this backend never made is one that is gone.
        let Ok(version) = version.parse::<i64>() else {
            return Ok(None);
        };
        let kept = sqlx::query(
            "SELECT sealed_key, sealed_value FROM p_secrets_ever.secret_versions
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = $4
               AND version = $5",
        )
        .bind(target.workspace.to_string())
        .bind(scope_of(target))
        .bind(environment)
        .bind(name)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?;
        if let Some(row) = kept {
            let sealed_key: String = row.try_get("sealed_key").map_err(pg)?;
            let sealed_value: String = row.try_get("sealed_value").map_err(pg)?;
            return self
                .open(
                    &version_aad(target, environment, name, version),
                    &sealed_key,
                    &sealed_value,
                )
                .map(Some);
        }
        // A value written before versions existed has no kept row: it is its own version while
        // it is the current one.
        let current = sqlx::query(
            "SELECT sealed_key, sealed_value FROM p_secrets_ever.secret_values
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = $4
               AND version = $5",
        )
        .bind(target.workspace.to_string())
        .bind(scope_of(target))
        .bind(environment)
        .bind(name)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(pg)?;
        current
            .map(|row| {
                let sealed_key: String = row.try_get("sealed_key").map_err(pg)?;
                let sealed_value: String = row.try_get("sealed_value").map_err(pg)?;
                self.open(&aad(target, environment, name), &sealed_key, &sealed_value)
            })
            .transpose()
    }

    /// Two queries however many reads, each value opened with its own AAD as one read opens it:
    /// the versions kept for the reads that pin one this backend made, then the current values of
    /// the rest. A current value is the one asked when its version is the one pinned (a value
    /// written before versions existed has no kept row), else (the pinned one is gone, or was
    /// never made here) it stands in, told as expired; with no version pinned, it is the value.
    async fn resolve_versions(
        &self,
        reads: &[VersionRead],
    ) -> Result<Vec<Result<VersionFound, SecretsError>>, SecretsError> {
        let mut found: Vec<Option<Result<VersionFound, SecretsError>>> =
            reads.iter().map(|_| None).collect();
        let (pinned, versions): (Vec<usize>, Vec<i64>) = reads
            .iter()
            .enumerate()
            .filter_map(|(i, r)| Some((i, r.version.as_deref()?.parse::<i64>().ok()?)))
            .unzip();
        if !pinned.is_empty() {
            let rows = sqlx::query(
                "SELECT k.at, k.version, v.sealed_key, v.sealed_value
                 FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[],
                             $5::bigint[], $6::int[])
                      AS k(workspace_id, scope, environment, name, version, at)
                 JOIN p_secrets_ever.secret_versions v
                   ON v.workspace_id = k.workspace_id AND v.scope = k.scope
                  AND v.environment = k.environment AND v.name = k.name
                  AND v.version = k.version",
            )
            .bind(column(reads, &pinned, |r| r.target.workspace.to_string()))
            .bind(column(reads, &pinned, |r| scope_of(&r.target)))
            .bind(column(reads, &pinned, |r| r.environment.clone()))
            .bind(column(reads, &pinned, |r| r.name.clone()))
            .bind(&versions)
            .bind(positions(&pinned)?)
            .fetch_all(&self.pool)
            .await
            .map_err(pg)?;
            for row in rows {
                let i = position(&row, reads.len())?;
                let read = &reads[i];
                let version: i64 = row.try_get("version").map_err(pg)?;
                let sealed_key: String = row.try_get("sealed_key").map_err(pg)?;
                let sealed_value: String = row.try_get("sealed_value").map_err(pg)?;
                found[i] = Some(
                    self.open(
                        &version_aad(&read.target, &read.environment, &read.name, version),
                        &sealed_key,
                        &sealed_value,
                    )
                    .map(VersionFound::Value),
                );
            }
        }
        let rest: Vec<usize> = (0..reads.len()).filter(|i| found[*i].is_none()).collect();
        if !rest.is_empty() {
            let rows = sqlx::query(
                "SELECT k.at, c.version, c.sealed_key, c.sealed_value
                 FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::int[])
                      AS k(workspace_id, scope, environment, name, at)
                 JOIN p_secrets_ever.secret_values c
                   ON c.workspace_id = k.workspace_id AND c.scope = k.scope
                  AND c.environment = k.environment AND c.name = k.name",
            )
            .bind(column(reads, &rest, |r| r.target.workspace.to_string()))
            .bind(column(reads, &rest, |r| scope_of(&r.target)))
            .bind(column(reads, &rest, |r| r.environment.clone()))
            .bind(column(reads, &rest, |r| r.name.clone()))
            .bind(positions(&rest)?)
            .fetch_all(&self.pool)
            .await
            .map_err(pg)?;
            for row in rows {
                let i = position(&row, reads.len())?;
                if found[i].is_some() {
                    continue;
                }
                let read = &reads[i];
                let current: i64 = row.try_get("version").map_err(pg)?;
                let sealed_key: String = row.try_get("sealed_key").map_err(pg)?;
                let sealed_value: String = row.try_get("sealed_value").map_err(pg)?;
                let asked = read.version.as_deref();
                found[i] = Some(
                    self.open(
                        &aad(&read.target, &read.environment, &read.name),
                        &sealed_key,
                        &sealed_value,
                    )
                    .map(|value| {
                        if asked.is_none_or(|v| v.parse::<i64>().ok() == Some(current)) {
                            VersionFound::Value(value)
                        } else {
                            VersionFound::Expired(value)
                        }
                    }),
                );
            }
        }
        Ok(found
            .into_iter()
            .map(|f| f.unwrap_or(Ok(VersionFound::Missing)))
            .collect())
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        Ok(sqlx::query(
            "DELETE FROM p_secrets_ever.secret_values
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = $4",
        )
        .bind(target.workspace.to_string())
        .bind(scope_of(target))
        .bind(environment)
        .bind(name)
        .execute(&self.pool)
        .await
        .map_err(pg)?
        .rows_affected()
            > 0)
    }

    /// The value and every kept version of it, in one transaction (spec 081: a disconnected
    /// account's credential leaves nothing behind).
    async fn erase(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        let mut tx = self.pool.begin().await.map_err(pg)?;
        let current = sqlx::query(
            "DELETE FROM p_secrets_ever.secret_values
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = $4",
        )
        .bind(target.workspace.to_string())
        .bind(scope_of(target))
        .bind(environment)
        .bind(name)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected();
        let versions = sqlx::query(
            "DELETE FROM p_secrets_ever.secret_versions
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = $4",
        )
        .bind(target.workspace.to_string())
        .bind(scope_of(target))
        .bind(environment)
        .bind(name)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected();
        tx.commit().await.map_err(pg)?;
        Ok(current + versions > 0)
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        let rows = sqlx::query(
            "SELECT name, sealed_key, sealed_value FROM p_secrets_ever.secret_values
             WHERE workspace_id = $1 AND scope = $2 AND environment = $3 AND name = ANY($4)",
        )
        .bind(target.workspace.to_string())
        .bind(scope_of(target))
        .bind(environment)
        .bind(names)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)?;
        let mut out = BTreeMap::new();
        for r in rows {
            let name: String = r.try_get("name").map_err(pg)?;
            let sealed_key: String = r.try_get("sealed_key").map_err(pg)?;
            let sealed_value: String = r.try_get("sealed_value").map_err(pg)?;
            let value = self.open(&aad(target, environment, &name), &sealed_key, &sealed_value)?;
            out.insert(name, value);
        }
        Ok(out)
    }
}

/// The plugin.
#[derive(Default)]
pub struct EverSecretsPlugin {
    backend: std::sync::OnceLock<EverSecrets>,
}

impl EverSecretsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// The daily prune of kept versions.
struct Prune(EverSecrets);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> JobOutcome {
        match self.0.prune().await {
            Ok(_) => JobOutcome::Done,
            Err(SecretsError::Other(e)) => e.into(),
            Err(other) => OneError::Internal(other.to_string()).into(),
        }
    }
}

#[async_trait]
impl Plugin for EverSecretsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        // Only the data key is sealed with the ring; the value is sealed with the data key.
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_secrets_ever.secret_values",
                column: "sealed_key",
                key: &["workspace_id", "scope", "environment", "name"],
                aad: "secrets-ever:{workspace_id}/{scope}/{environment}/{name}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_secrets_ever.secret_versions",
                column: "sealed_key",
                key: &["workspace_id", "scope", "environment", "name", "version"],
                aad: "secrets-ever:{workspace_id}/{scope}/{environment}/{name}@{version}",
                seals_plain: false,
            },
        ]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_secrets_ever",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let backend = EverSecrets::new(
            r.require::<PgPool>(MANIFEST.id)?,
            r.require::<Arc<Sealer>>(MANIFEST.id)?,
        );
        r.require::<SecretsBackends>(MANIFEST.id)?
            .register(Arc::new(backend.clone()))
            .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e.to_string()))?;
        let _ = self.backend.set(backend);
        Ok(())
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.backend
            .get()
            .map(|b| vec![Arc::new(Prune(b.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: PRUNE_JOB,
            every: Duration::from_hours(24),
            payload: serde_json::json!({}),
        }]
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use ever_one_crypto::Sealer;
    use ever_one_secrets_api::SecretValue;

    #[test]
    fn envelopes_are_bound_to_their_address() {
        let ring = Sealer::ephemeral().unwrap();
        let (k, v) = super::seal(&ring, "a/b/production/X", &SecretValue::new("hunter2")).unwrap();
        assert!(!v.contains("hunter2"));
        assert_eq!(
            super::open(&ring, "a/b/production/X", &k, &v).unwrap(),
            SecretValue::new("hunter2")
        );
        assert!(super::open(&ring, "a/b/preview/X", &k, &v).is_err());
    }

    /// Spec 081: this backend keeps its own `erase` (values and versions)
    /// and says so, so `accounts` may keep a connected account's credential here.
    #[tokio::test]
    async fn it_erases_every_version_and_says_so() {
        use ever_one_secrets_api::SecretsBackend as _;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@localhost:1/never")
            .unwrap();
        let ever = super::EverSecrets::new(pool, std::sync::Arc::new(Sealer::ephemeral().unwrap()));
        assert!(ever.readable() && ever.addresses_slots() && ever.erases_versions());
    }
}
