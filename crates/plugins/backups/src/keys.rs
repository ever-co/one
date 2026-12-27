//! Backup keys (decision 16): one age X25519 key per workspace, made on first use. Modes:
//! `ever` (One holds the identity, sealed), `dual` (One's identity and the customer's recipient),
//! `customer` (the customer's recipient only: One cannot decrypt). Rotation makes a new active key
//! for new backups and retires the old one, whose identity stays while its backups live.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};
use sqlx::PgPool;

/// The associated data a key's identity is sealed under (the plugin's `sealed_columns`).
pub(crate) fn aad(id: &str) -> String {
    format!("backups:key:{id}")
}

/// A key as the catalogue holds it (never its identity).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// `bkk_…`.
    pub id: String,
    /// `ever`, `dual` or `customer`.
    pub mode: String,
    /// The age recipients new backups are encrypted to.
    pub recipients: Vec<String>,
}

/// The recipients of a key in `mode`: One's own (when it holds an identity) and the customer's.
///
/// # Errors
/// A mode that needs the customer's recipient without one, or with one that is not an age
/// X25519 recipient; an unknown mode.
pub fn recipients(
    mode: &str,
    ones: Option<&str>,
    customer: Option<&str>,
) -> Result<Vec<String>, OneError> {
    let customer = customer.map(str::trim).filter(|r| !r.is_empty());
    if let Some(r) = customer
        && !ever_one_workspace_export::valid_recipient(r)
    {
        return Err(OneError::invalid(
            "invalid-input: the customer's recipient is an age X25519 recipient (age1…)",
        ));
    }
    match (mode, ones, customer) {
        ("ever", Some(o), None) => Ok(vec![o.to_owned()]),
        ("ever", _, Some(_)) => Err(OneError::invalid(
            "invalid-input: mode `ever` takes no recipient of the customer's (use `dual`)",
        )),
        ("dual", Some(o), Some(c)) => Ok(vec![o.to_owned(), c.to_owned()]),
        ("customer", None, Some(c)) => Ok(vec![c.to_owned()]),
        ("dual" | "customer", _, None) => Err(OneError::invalid(format!(
            "invalid-input: mode `{mode}` needs the customer's age recipient"
        ))),
        ("ever" | "dual" | "customer", _, _) => Err(OneError::internal(format!(
            "a `{mode}` key's identity is wrong"
        ))),
        _ => Err(OneError::invalid(format!(
            "invalid-input: no key mode `{mode}` (ever, dual, customer)"
        ))),
    }
}

/// The workspace's active key (`None`: One's own instance-verification key), made in mode `ever`
/// on first use.
///
/// # Errors
/// The store's; no key ring to seal a new identity with.
pub async fn active(
    pool: &PgPool,
    ring: Option<&Sealer>,
    workspace: Option<WorkspaceId>,
) -> Result<Key, OneError> {
    let workspace = workspace.map(|w| w.to_string());
    if let Some(key) = read_active(pool, workspace.as_deref()).await? {
        return Ok(key);
    }
    let made = insert(pool, ring, workspace.as_deref(), "ever", None).await;
    match made {
        Ok(key) => Ok(key),
        // Another caller made it first: theirs is the key. Any other failure is the answer.
        Err(e) => read_active(pool, workspace.as_deref()).await?.ok_or(e),
    }
}

async fn read_active(pool: &PgPool, workspace: Option<&str>) -> Result<Option<Key>, OneError> {
    let row: Option<(String, String, Vec<String>)> = sqlx::query_as(
        "SELECT id, mode, recipients FROM p_backups.keys
          WHERE workspace_id IS NOT DISTINCT FROM $1 AND state = 'active'",
    )
    .bind(workspace)
    .fetch_optional(pool)
    .await
    .map_err(OneError::internal)?;
    Ok(row.map(|(id, mode, recipients)| Key {
        id,
        mode,
        recipients,
    }))
}

/// A new active key in `mode`; the caller retires the old one in the same transaction when it
/// rotates.
async fn insert(
    pool: &PgPool,
    ring: Option<&Sealer>,
    workspace: Option<&str>,
    mode: &str,
    customer: Option<&str>,
) -> Result<Key, OneError> {
    let id = format!("bkk_{}", ulid::Ulid::new().to_string().to_lowercase());
    let (ones, sealed) = if mode == "customer" {
        (None, None)
    } else {
        let ring = ring.ok_or_else(|| {
            OneError::NotConfigured("a backup key needs the installation's key ring".into())
        })?;
        let pair = ever_one_workspace_export::generate();
        let sealed = ring
            .seal_str(&pair.identity, &aad(&id))
            .map_err(OneError::internal)?;
        (Some(pair.recipient), Some(sealed))
    };
    let recipients = recipients(mode, ones.as_deref(), customer)?;
    let mut tx = pool.begin().await.map_err(OneError::internal)?;
    sqlx::query(
        "UPDATE p_backups.keys SET state = 'retired', retired_at = now()
          WHERE workspace_id IS NOT DISTINCT FROM $1 AND state = 'active'",
    )
    .bind(workspace)
    .execute(&mut *tx)
    .await
    .map_err(OneError::internal)?;
    sqlx::query(
        "INSERT INTO p_backups.keys (id, workspace_id, mode, recipients, identity_sealed)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&id)
    .bind(workspace)
    .bind(mode)
    .bind(&recipients)
    .bind(&sealed)
    .execute(&mut *tx)
    .await
    .map_err(OneError::internal)?;
    tx.commit().await.map_err(OneError::internal)?;
    Ok(Key {
        id,
        mode: mode.to_owned(),
        recipients,
    })
}

/// The identity of key `id` (`None`: a `customer` key, which One cannot open).
///
/// # Errors
/// An unknown key; no key ring; an identity that does not open with it.
pub async fn identity(
    pool: &PgPool,
    ring: Option<&Sealer>,
    id: &str,
) -> Result<Option<String>, OneError> {
    let sealed: Option<Option<String>> =
        sqlx::query_scalar("SELECT identity_sealed FROM p_backups.keys WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(OneError::internal)?;
    let Some(sealed) = sealed.ok_or_else(|| OneError::not_found("unknown-backup-key"))? else {
        return Ok(None);
    };
    let ring = ring.ok_or_else(|| {
        OneError::NotConfigured("a backup key needs the installation's key ring".into())
    })?;
    ring.open_str(&sealed, &aad(id))
        .map(Some)
        .map_err(|_| OneError::internal("a backup key does not open with this key ring"))
}

fn view(key: &Key, state: &str) -> Value {
    json!({
        "id": key.id,
        "mode": key.mode,
        "state": state,
        "recipients": key.recipients,
        "fingerprints": key
            .recipients
            .iter()
            .map(|r| ever_one_workspace_export::fingerprint(r))
            .collect::<Vec<_>>(),
    })
}

/// `backups.keys.list`: the workspace's keys, the active one first (made if there is none).
pub(crate) struct List {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Option<Arc<Sealer>>,
}

#[async_trait]
impl Action for List {
    fn name(&self) -> &'static str {
        "backups.keys.list"
    }

    fn description(&self) -> &'static str {
        "List this workspace's backup keys: the active one new backups are encrypted to, and the retired ones its older backups still need. Shows each key's mode and recipients, never an identity."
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
        active(&self.pool, self.sealer.as_deref(), Some(cx.workspace)).await?;
        let rows: Vec<(String, String, Vec<String>, String)> = sqlx::query_as(
            "SELECT id, mode, recipients, state FROM p_backups.keys WHERE workspace_id = $1
              ORDER BY state = 'active' DESC, created_at DESC",
        )
        .bind(cx.workspace.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(OneError::internal)?;
        Ok(json!({
            "keys": rows
                .iter()
                .map(|(id, mode, recipients, state)| {
                    view(
                        &Key { id: id.clone(), mode: mode.clone(), recipients: recipients.clone() },
                        state,
                    )
                })
                .collect::<Vec<_>>()
        }))
    }
}

/// `backups.keys.rotate`: a new active key, in the same mode or another; the old key is retired
/// (kept while its backups live). Audited.
pub(crate) struct Rotate {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Option<Arc<Sealer>>,
}

#[async_trait]
impl Action for Rotate {
    fn name(&self) -> &'static str {
        "backups.keys.rotate"
    }

    fn description(&self) -> &'static str {
        "Make a new backup key for this workspace's new backups, optionally in another mode: `ever` (Ever One holds the key and verifies and restores on its own), `dual` (Ever One's key and the customer's age recipient) or `customer` (the customer's age recipient only: Ever One cannot decrypt, so it verifies integrity only and a restore asks for the identity). Older backups keep the key they were made with."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": { "type": "string", "enum": ["ever", "dual", "customer"],
                          "description": "The new key's mode (default: the current key's)." },
                "recipient": { "type": "string", "maxLength": 200,
                               "description": "The customer's age X25519 recipient (age1…), for `dual` and `customer`." }
            },
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        crate::KEYS
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let current = active(&self.pool, self.sealer.as_deref(), Some(cx.workspace)).await?;
        let mode = input["mode"].as_str().unwrap_or(&current.mode).to_owned();
        let customer = input["recipient"].as_str().map(str::to_owned).or_else(|| {
            // Rotating a `dual` or `customer` key keeps the customer's recipient unless a new one
            // is given.
            (mode != "ever" && current.mode != "ever")
                .then(|| current.recipients.last().cloned())
                .flatten()
        });
        let workspace = cx.workspace.to_string();
        let key = insert(
            &self.pool,
            self.sealer.as_deref(),
            Some(&workspace),
            &mode,
            customer.as_deref(),
        )
        .await?;
        let mut conn = self.pool.acquire().await.map_err(OneError::internal)?;
        ever_one_audit::record(
            &mut conn,
            &ever_one_audit::Entry::new(&cx.principal, "backups.key_rotated")
                .in_workspace(cx.workspace)
                .target(key.id.clone())
                .data(json!({ "mode": key.mode, "retired": current.id })),
        )
        .await
        .map_err(OneError::from)?;
        Ok(view(&key, "active"))
    }
}
