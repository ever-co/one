//! Backup destinations (decisions 5-7): where a workspace's backups go. A destination is added only
//! after its `check` passes (a failure refuses it); its credentials are sealed and never shown
//! again; `backups.destinations.check` re-reads its health. A workspace names a bucket
//! (`s3`); a directory on Ever One's own disk (`fs`) is the operator's.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_backup_api::{BackupDestinations, DestinationConfig, DestinationSecrets, Health};
use ever_one_core::OneError;
use ever_one_crypto::Sealer;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};
use sqlx::PgPool;

/// The associated data a destination's credentials are sealed under (`sealed_columns`).
pub(crate) fn aad(id: &str) -> String {
    format!("backups:destination:{id}")
}

/// The providers a workspace may name (`fs` writes to Ever One's own disk: the operator's).
const WORKSPACE_PROVIDERS: [&str; 3] = ["s3", "sftp", "fake"];

/// A team keeps at most this many destinations.
const MAX_DESTINATIONS: i64 = 20;

/// The columns a destination's view reads, in [`view`]'s order.
const COLUMNS: &str = "id, name, provider, preset, endpoint, region, bucket, prefix, path_style, \
     residency_code, health, last_error, versioning, object_lock_days, \
     to_char(last_checked_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";

type Row = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    bool,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<i32>,
    Option<String>,
    Option<String>,
);

fn view(r: &Row) -> Value {
    json!({
        "id": r.0, "name": r.1, "provider": r.2, "preset": r.3, "endpoint": r.4, "region": r.5,
        "bucket": r.6, "prefix": r.7, "path_style": r.8, "residency_code": r.9, "health": r.10,
        "last_error": r.11, "versioning": r.12, "object_lock_days": r.13,
        "last_checked_at": r.14, "created_at": r.15,
    })
}

fn versioning(health: &Health) -> Option<&'static str> {
    health
        .versioning
        .map(|on| if on { "enabled" } else { "disabled" })
}

fn sealer(s: Option<&Sealer>) -> Result<&Sealer, OneError> {
    s.ok_or_else(|| {
        OneError::NotConfigured("a backup destination needs the installation's key ring".into())
    })
}

fn text(input: &Value, field: &str, max: usize) -> Result<Option<String>, OneError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.len() <= max => {
            Ok(Some(s.trim().to_owned()).filter(|s| !s.is_empty()))
        }
        Some(_) => Err(OneError::invalid(format!(
            "invalid-input: `{field}` is a string of at most {max} characters"
        ))),
    }
}

/// The credentials an input gives: a map of the provider's own fields (`access_key`,
/// `secret_key`).
fn credentials(input: &Value) -> Result<DestinationSecrets, OneError> {
    let Some(fields) = input.get("credentials") else {
        return Ok(DestinationSecrets::default());
    };
    let bad = || {
        OneError::invalid(
            "invalid-input: `credentials` maps at most 8 field names to strings of at most 4096 characters",
        )
    };
    let fields = fields.as_object().ok_or_else(bad)?;
    if fields.len() > 8 {
        return Err(bad());
    }
    let mut out = BTreeMap::new();
    for (name, value) in fields {
        let value = value.as_str().filter(|v| v.len() <= 4096).ok_or_else(bad)?;
        if name.is_empty() || name.len() > 64 {
            return Err(bad());
        }
        out.insert(name.clone(), value.to_owned());
    }
    Ok(DestinationSecrets(out))
}

/// Opens a stored destination with its credentials.
pub(crate) async fn open(
    pool: &PgPool,
    ring: Option<&Sealer>,
    registry: &BackupDestinations,
    workspace: Option<&str>,
    id: &str,
) -> Result<Arc<dyn ever_one_backup_api::BackupDestination>, OneError> {
    type Stored = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        bool,
        Option<String>,
    );
    let row: Option<Stored> = sqlx::query_as(
        "SELECT provider, endpoint, region, bucket, prefix, path_style, credentials_sealed
           FROM p_backups.destinations
          WHERE id = $1 AND deleted_at IS NULL
            AND ($2::text IS NULL OR workspace_id = $2)",
    )
    .bind(id)
    .bind(workspace)
    .fetch_optional(pool)
    .await
    .map_err(OneError::internal)?;
    let (provider, endpoint, region, bucket, prefix, path_style, sealed) =
        row.ok_or_else(|| OneError::not_found("unknown-backup-destination"))?;
    let secrets = match sealed {
        Some(sealed) => {
            let json = sealer(ring)?.open_str(&sealed, &aad(id)).map_err(|_| {
                OneError::internal("a destination's credentials do not open with this key ring")
            })?;
            DestinationSecrets(serde_json::from_str(&json).map_err(OneError::internal)?)
        }
        None => DestinationSecrets::default(),
    };
    registry
        .open(
            &DestinationConfig {
                id: id.to_owned(),
                provider,
                endpoint,
                region,
                bucket,
                prefix,
                path_style,
            },
            &secrets,
        )
        .map_err(|e| OneError::invalid(format!("the destination does not open: {e}")))
}

/// `backups.destinations.add`.
pub(crate) struct Add {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Option<Arc<Sealer>>,
    pub(crate) registry: BackupDestinations,
}

#[async_trait]
impl Action for Add {
    fn name(&self) -> &'static str {
        "backups.destinations.add"
    }

    fn description(&self) -> &'static str {
        "Add a backup destination for this workspace: an S3-compatible bucket (a preset fills the endpoint and addressing). Ever One writes, reads and removes a probe object first and refuses the destination when that fails; it then reads the bucket's versioning and object lock. The credentials are stored encrypted and never shown again."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "minLength": 1, "maxLength": 100 },
                "provider": { "type": "string", "enum": WORKSPACE_PROVIDERS },
                "preset": { "type": "string", "maxLength": 64,
                            "description": "The provider's preset id the form used (see `backups.destinations.presets`)." },
                "endpoint": { "type": "string", "maxLength": 2048,
                              "description": "`https://…` (a preset's pattern, filled in)." },
                "region": { "type": "string", "maxLength": 64 },
                "bucket": { "type": "string", "maxLength": 63 },
                "prefix": { "type": "string", "maxLength": 512,
                            "description": "Where under the bucket backups go (may be empty)." },
                "path_style": { "type": "boolean" },
                "residency_code": { "type": "string", "maxLength": 32,
                                    "description": "Where the bucket keeps data (`eu`, `us`, `*` for anywhere)." },
                "credentials": { "type": "object", "writeOnly": true,
                                 "description": "The provider's credential fields: `access_key` and `secret_key` for S3.",
                                 "additionalProperties": { "type": "string" } }
            },
            "required": ["name", "provider"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        crate::WRITE
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let name = text(&input, "name", 100)?
            .ok_or_else(|| OneError::invalid("invalid-input: a destination has a name"))?;
        let provider = text(&input, "provider", 16)?.unwrap_or_default();
        if !WORKSPACE_PROVIDERS.contains(&provider.as_str()) {
            return Err(OneError::invalid(format!(
                "invalid-input: a workspace's destination is one of {} (a directory on Ever One's own disk is the operator's)",
                WORKSPACE_PROVIDERS.join(", ")
            )));
        }
        let id = format!("bkd_{}", ulid::Ulid::new().to_string().to_lowercase());
        let config = DestinationConfig {
            id: id.clone(),
            provider: provider.clone(),
            endpoint: text(&input, "endpoint", 2048)?,
            region: text(&input, "region", 64)?,
            bucket: text(&input, "bucket", 63)?,
            prefix: text(&input, "prefix", 512)?.unwrap_or_default(),
            path_style: input["path_style"].as_bool().unwrap_or(true),
        };
        let secrets = credentials(&input)?;
        let destination = self
            .registry
            .open(&config, &secrets)
            .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
        // Decision 7: the check on create; a failure refuses the destination.
        let health = destination
            .check()
            .await
            .map_err(|e| OneError::invalid(format!("destination-check-failed: {e}")))?;
        let sealed = if secrets.0.is_empty() {
            None
        } else {
            let json = serde_json::to_string(&secrets.0).map_err(OneError::internal)?;
            Some(
                sealer(self.sealer.as_deref())?
                    .seal_str(&json, &aad(&id))
                    .map_err(OneError::internal)?,
            )
        };
        let workspace = cx.workspace.to_string();
        let mut tx = self.pool.begin().await.map_err(OneError::internal)?;
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_backups.destinations WHERE workspace_id = $1 AND deleted_at IS NULL",
        )
        .bind(&workspace)
        .fetch_one(&mut *tx)
        .await
        .map_err(OneError::internal)?;
        if held >= MAX_DESTINATIONS {
            return Err(OneError::invalid(format!(
                "invalid-input: a team keeps at most {MAX_DESTINATIONS} backup destinations"
            )));
        }
        let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO p_backups.destinations
               (id, workspace_id, name, provider, preset, endpoint, region, bucket, prefix,
                path_style, residency_code, credentials_sealed, versioning, object_lock_days,
                health, last_checked_at, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, 'healthy', now(), $15)
             ON CONFLICT DO NOTHING
             RETURNING {COLUMNS}"
        )))
        .bind(&id)
        .bind(&workspace)
        .bind(&name)
        .bind(&provider)
        .bind(text(&input, "preset", 64)?)
        .bind(&config.endpoint)
        .bind(&config.region)
        .bind(&config.bucket)
        .bind(&config.prefix)
        .bind(config.path_style)
        .bind(text(&input, "residency_code", 32)?.unwrap_or_else(|| "*".to_owned()))
        .bind(&sealed)
        .bind(versioning(&health))
        .bind(health.object_lock_days.and_then(|d| i32::try_from(d).ok()))
        .bind(cx.principal.account().map(|a| a.to_string()))
        .fetch_optional(&mut *tx)
        .await
        .map_err(OneError::internal)?;
        let row = row.ok_or_else(|| {
            OneError::conflict(format!("a destination named `{name}` already exists"))
        })?;
        ever_one_audit::record(
            &mut tx,
            &ever_one_audit::Entry::new(&cx.principal, "backups.destination_added")
                .in_workspace(cx.workspace)
                .target(id.clone())
                .data(json!({ "name": name, "provider": provider, "bucket": config.bucket })),
        )
        .await
        .map_err(OneError::from)?;
        tx.commit().await.map_err(OneError::internal)?;
        let mut out = view(&row);
        out["clock_skew_s"] = json!(health.clock_skew_s);
        Ok(out)
    }
}

/// `backups.destinations.list`.
pub(crate) struct List {
    pub(crate) pool: PgPool,
}

#[async_trait]
impl Action for List {
    fn name(&self) -> &'static str {
        "backups.destinations.list"
    }

    fn description(&self) -> &'static str {
        "List this workspace's backup destinations with their health, versioning and object lock (never their credentials)."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    fn permission(&self) -> &'static str {
        crate::READ
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM p_backups.destinations
              WHERE workspace_id = $1 AND deleted_at IS NULL ORDER BY lower(name)"
        )))
        .bind(cx.workspace.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(OneError::internal)?;
        Ok(json!({ "destinations": rows.iter().map(view).collect::<Vec<_>>() }))
    }
}

/// `backups.destinations.check`: the check again, its outcome on the destination.
pub(crate) struct Check {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Option<Arc<Sealer>>,
    pub(crate) registry: BackupDestinations,
}

#[async_trait]
impl Action for Check {
    fn name(&self) -> &'static str {
        "backups.destinations.check"
    }

    fn description(&self) -> &'static str {
        "Check a backup destination now: write, read and remove a probe object, and read the bucket's versioning and object lock. The outcome becomes the destination's health."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "id": { "type": "string", "maxLength": 64 } },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        crate::WRITE
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let id = input["id"].as_str().unwrap_or_default();
        let workspace = cx.workspace.to_string();
        let destination = open(
            &self.pool,
            self.sealer.as_deref(),
            &self.registry,
            Some(&workspace),
            id,
        )
        .await?;
        let outcome = destination.check().await;
        let (health, error, versioning_, lock) = match &outcome {
            Ok(h) => ("healthy", None, versioning(h), h.object_lock_days),
            Err(e) => ("failing", Some(e.to_string()), None, None),
        };
        let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE p_backups.destinations
                SET health = $3, last_error = $4, last_checked_at = now(),
                    versioning = coalesce($5, versioning),
                    object_lock_days = CASE WHEN $3 = 'healthy' THEN $6 ELSE object_lock_days END
              WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL
              RETURNING {COLUMNS}"
        )))
        .bind(id)
        .bind(&workspace)
        .bind(health)
        .bind(&error)
        .bind(versioning_)
        .bind(lock.and_then(|d| i32::try_from(d).ok()))
        .fetch_one(&self.pool)
        .await
        .map_err(OneError::internal)?;
        Ok(view(&row))
    }
}

/// `backups.destinations.remove`: the destination is forgotten (its objects stay in the bucket).
/// Refused while a policy writes to it.
pub(crate) struct Remove {
    pub(crate) pool: PgPool,
}

#[async_trait]
impl Action for Remove {
    fn name(&self) -> &'static str {
        "backups.destinations.remove"
    }

    fn description(&self) -> &'static str {
        "Remove a backup destination from this workspace. The backups already in the bucket stay there; Ever One forgets the destination and its credentials. Refused while a backup policy writes to it."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "id": { "type": "string", "maxLength": 64 } },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        crate::DELETE
    }

    fn destructive(&self) -> bool {
        true
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let id = input["id"].as_str().unwrap_or_default();
        let workspace = cx.workspace.to_string();
        let mut tx = self.pool.begin().await.map_err(OneError::internal)?;
        let policies: i64 =
            sqlx::query_scalar("SELECT count(*) FROM p_backups.policies WHERE destination_id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .map_err(OneError::internal)?;
        if policies > 0 {
            return Err(OneError::conflict(format!(
                "destination-in-use: {policies} backup polic{} write to it; point them elsewhere first",
                if policies == 1 { "y" } else { "ies" }
            )));
        }
        let gone = sqlx::query(
            "UPDATE p_backups.destinations SET deleted_at = now(), credentials_sealed = NULL
              WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
        )
        .bind(id)
        .bind(&workspace)
        .execute(&mut *tx)
        .await
        .map_err(OneError::internal)?
        .rows_affected();
        if gone == 0 {
            return Err(OneError::not_found("unknown-backup-destination"));
        }
        ever_one_audit::record(
            &mut tx,
            &ever_one_audit::Entry::new(&cx.principal, "backups.destination_removed")
                .in_workspace(cx.workspace)
                .target(id.to_owned()),
        )
        .await
        .map_err(OneError::from)?;
        tx.commit().await.map_err(OneError::internal)?;
        Ok(json!({ "id": id, "removed": true }))
    }
}

/// `backups.destinations.presets`: what a form offers per provider.
pub(crate) struct Presets {
    pub(crate) registry: BackupDestinations,
}

#[async_trait]
impl Action for Presets {
    fn name(&self) -> &'static str {
        "backups.destinations.presets"
    }

    fn description(&self) -> &'static str {
        "List the destination providers a workspace may use here and their presets (endpoint pattern and addressing)."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    fn permission(&self) -> &'static str {
        crate::READ
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, _cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
        let providers: Vec<Value> = self
            .registry
            .ids()
            .into_iter()
            .filter(|id| WORKSPACE_PROVIDERS.contains(&id.as_str()))
            .filter_map(|id| self.registry.get(&id))
            .map(|p| json!({ "id": p.id(), "presets": p.presets() }))
            .collect();
        Ok(json!({ "providers": providers }))
    }
}
