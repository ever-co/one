//! What One answers its gateways over the link (the contract's `GatewayControl`, T16 part 3), once
//! the link's router has proven a request by the gateway's control key.
//!
//! - `key`: the public control key the installation gave One, when its thumbprint is the one the
//!   request names.
//! - `newer`: the newest document above the gateway's, as soon as one is signed (this copy of One
//!   wakes at once; another copy's within [`LOOK_AGAIN`]), at the latest after the hold.
//! - `part`: a part of one of its kept documents.
//! - `report`: each number taken once, kept [`NUMBERS_KEPT`] hours as the gateway keeps its
//!   reports; the newest report kept on the gateway, with the version it says is in force.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_app_gateway_api::{GatewayControl, Reported};
use ever_one_core::OneError;
use ever_one_crypto::es256::Es256PublicKey;
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};
use tokio::sync::Notify;

use crate::document::offer;

pub(crate) mod changes;

/// How long a report's number is kept, in hours: as long as the gateway keeps its reports (rule 7).
pub const NUMBERS_KEPT: i32 = 24;

/// How often a held question looks again for a document another copy of One signed.
pub const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// How long a key that is not a gateway's is remembered as such, so that requests under it do not
/// each read the store (the review of #42, N6). Short: a key the installation gives One counts
/// within it.
pub const MISS_KEPT: Duration = Duration::from_secs(10);

/// The most keys remembered as no gateway's; past it, the oldest go.
pub const MISSES_MOST: usize = 1024;

/// Keys that are no gateway's, by gateway and thumbprint, with when they were looked up.
#[derive(Default)]
struct Misses(std::sync::Mutex<std::collections::HashMap<(String, String), std::time::Instant>>);

impl Misses {
    fn knows(&self, gateway: &str, key: &str) -> bool {
        let misses = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        misses
            .get(&(gateway.to_owned(), key.to_owned()))
            .is_some_and(|at| at.elapsed() < MISS_KEPT)
    }

    fn note(&self, gateway: &str, key: &str) {
        let mut misses = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        misses.retain(|_, at| at.elapsed() < MISS_KEPT);
        if misses.len() >= MISSES_MOST {
            let oldest = misses
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                misses.remove(&oldest);
            }
        }
        misses.insert(
            (gateway.to_owned(), key.to_owned()),
            std::time::Instant::now(),
        );
    }
}

fn db_error(e: &sqlx::Error) -> OneError {
    OneError::internal(format!("app-gateway: the link's store: {e}"))
}

/// Bounds a version to the table's.
fn as_stored(version: u64) -> i64 {
    i64::try_from(version).unwrap_or(i64::MAX)
}

/// The control key of `gateway` whose thumbprint is `key`.
///
/// # Errors
/// The database's.
pub async fn key_of(
    conn: &mut PgConnection,
    gateway: &str,
    key: &str,
) -> Result<Option<Map<String, Value>>, OneError> {
    let jwk: Option<Option<Value>> = sqlx::query_scalar(
        "SELECT control_key_jwk FROM p_app_gateway.gateways WHERE id = $1 AND removed_at IS NULL",
    )
    .bind(gateway)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let Some(Value::Object(jwk)) = jwk.flatten() else {
        return Ok(None);
    };
    let public = Es256PublicKey::from_jwk(&Value::Object(jwk.clone()));
    Ok(public
        .filter(|public| public.thumbprint() == key)
        .map(|_| jwk))
}

/// The newest kept document of `gateway` above version `after`, as the gateway is offered it.
///
/// # Errors
/// The database's.
pub async fn newest_after(
    conn: &mut PgConnection,
    gateway: &str,
    after: u64,
) -> Result<Option<Value>, OneError> {
    let found: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT head, signature FROM p_app_gateway.policies
         WHERE gateway_id = $1 AND version > $2
         ORDER BY version DESC LIMIT 1",
    )
    .bind(gateway)
    .bind(as_stored(after))
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    Ok(found.map(|(head, signature)| offer(&head, &signature)))
}

/// The part `digest` of a kept document of `gateway`.
///
/// # Errors
/// The database's.
pub async fn part_of(
    conn: &mut PgConnection,
    gateway: &str,
    digest: &str,
) -> Result<Option<Vec<u8>>, OneError> {
    sqlx::query_scalar(
        "SELECT bytes FROM p_app_gateway.policy_parts WHERE gateway_id = $1 AND digest = $2",
    )
    .bind(gateway)
    .bind(digest)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))
}

/// Takes in report `number` of `gateway`, in the caller's transaction: [`Reported::Seen`] when the
/// number was taken within [`NUMBERS_KEPT`] hours. A new one is kept on the gateway when it is its
/// newest, and the version it says is in force counts as confirmed.
///
/// # Errors
/// The database's.
pub async fn report_in(
    conn: &mut PgConnection,
    gateway: &str,
    number: u64,
    report: &Value,
) -> Result<Reported, OneError> {
    let number = as_stored(number);
    sqlx::query(
        "DELETE FROM p_app_gateway.reports_seen
         WHERE gateway_id = $1 AND seen_at < now() - make_interval(hours => $2)",
    )
    .bind(gateway)
    .bind(NUMBERS_KEPT)
    .execute(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let taken: Option<i64> = sqlx::query_scalar(
        "INSERT INTO p_app_gateway.reports_seen (gateway_id, number) VALUES ($1, $2)
         ON CONFLICT DO NOTHING RETURNING number",
    )
    .bind(gateway)
    .bind(number)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    if taken.is_none() {
        return Ok(Reported::Seen);
    }
    let stored = report
        .pointer("/policy/stored")
        .and_then(Value::as_u64)
        .map(as_stored);
    sqlx::query(
        "UPDATE p_app_gateway.gateways SET
             report = CASE
                 WHEN report IS NULL OR jsonb_typeof(report -> 'number') IS DISTINCT FROM 'number'
                     OR (report ->> 'number')::numeric < $3
                 THEN $2 ELSE report END,
             last_seen_at = now(),
             confirmed_version = GREATEST(confirmed_version, COALESCE($4, 0)),
             late_since = CASE
                 WHEN GREATEST(confirmed_version, COALESCE($4, 0)) >= policy_version THEN NULL
                 ELSE late_since END
         WHERE id = $1",
    )
    .bind(gateway)
    .bind(report)
    .bind(number)
    .bind(stored)
    .execute(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    if let Some(stored) = stored {
        sqlx::query(
            "UPDATE p_app_gateway.policies SET confirmed_at = now()
             WHERE gateway_id = $1 AND version = $2 AND confirmed_at IS NULL",
        )
        .bind(gateway)
        .bind(stored)
        .execute(&mut *conn)
        .await
        .map_err(|e| db_error(&e))?;
    }
    Ok(Reported::Taken)
}

/// The link's answers from the plugin's tables. `signed` wakes the questions held here when this
/// copy of One signs a document.
#[derive(Clone)]
pub struct Control {
    pool: PgPool,
    signed: Arc<Notify>,
    misses: Arc<Misses>,
}

impl Control {
    /// The answers from `pool`, woken by `signed`.
    #[must_use]
    pub fn new(pool: PgPool, signed: Arc<Notify>) -> Self {
        Self {
            pool,
            signed,
            misses: Arc::default(),
        }
    }

    async fn conn(&self) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>, OneError> {
        self.pool.acquire().await.map_err(|e| db_error(&e))
    }
}

#[async_trait]
impl GatewayControl for Control {
    async fn key(&self, gateway: &str, key: &str) -> Result<Option<Map<String, Value>>, OneError> {
        if self.misses.knows(gateway, key) {
            return Ok(None);
        }
        let found = key_of(&mut *self.conn().await?, gateway, key).await?;
        if found.is_none() {
            self.misses.note(gateway, key);
        }
        Ok(found)
    }

    async fn newer(
        &self,
        gateway: &str,
        after: u64,
        hold: Duration,
    ) -> Result<Option<Value>, OneError> {
        let until = tokio::time::Instant::now() + hold;
        loop {
            // Made before the look, so a document signed after it still wakes this question.
            let signed = self.signed.notified();
            let found = newest_after(&mut *self.conn().await?, gateway, after).await?;
            if found.is_some() {
                return Ok(found);
            }
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            tokio::select! {
                () = signed => {}
                () = tokio::time::sleep(left.min(LOOK_AGAIN)) => {}
            }
        }
    }

    async fn part(&self, gateway: &str, digest: &str) -> Result<Option<Vec<u8>>, OneError> {
        part_of(&mut *self.conn().await?, gateway, digest).await
    }

    async fn probe(
        &self,
        gateway: &str,
        key: &str,
        program: &str,
        policy: u64,
    ) -> Result<bool, OneError> {
        probe_allowed(&mut *self.conn().await?, gateway, key, program, policy).await
    }

    async fn changes(
        &self,
        key: &str,
        batch: &ever_one_app_gateway_api::changes::Batch,
    ) -> Result<ever_one_app_gateway_api::changes::Delivery, OneError> {
        changes::receive(&mut *self.conn().await?, key, batch).await
    }

    async fn report(
        &self,
        gateway: &str,
        number: u64,
        report: &Value,
    ) -> Result<Reported, OneError> {
        let mut tx = self.pool.begin().await.map_err(|e| db_error(&e))?;
        let reported = report_in(&mut tx, gateway, number, report).await?;
        tx.commit().await.map_err(|e| db_error(&e))?;
        Ok(reported)
    }
}

/// A link proof authenticated at the start of a long poll can become
/// stale. Re-read key, binding and actual signed version together. No
/// observation from the reports table can authorize a test.
pub(crate) async fn probe_allowed(
    conn: &mut PgConnection,
    gateway: &str,
    key: &str,
    program: &str,
    policy: u64,
) -> Result<bool, OneError> {
    let Ok(version) = i64::try_from(policy) else {
        return Ok(false);
    };
    let jwk: Option<Value> = sqlx::query_scalar(
        "SELECT g.control_key_jwk FROM p_app_gateway.gateways g
         LEFT JOIN p_app_gateway.node_installations i ON i.gateway_id = g.id
         WHERE g.id = $1 AND g.removed_at IS NULL AND g.form = 'server'
           AND g.policy_version = $2 AND g.policy_version > 0
           AND g.control_key_jwk IS NOT NULL
           AND (i.gateway_id IS NULL OR (i.ready AND i.workspace_id = g.workspace_id
               AND i.target_id = g.target_id AND i.control_kid = $3 AND i.digest = $4))",
    )
    .bind(gateway)
    .bind(version)
    .bind(key)
    .bind(program)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    Ok(jwk
        .as_ref()
        .and_then(Es256PublicKey::from_jwk)
        .is_some_and(|public| public.thumbprint() == key))
}

#[cfg(test)]
mod tests;
