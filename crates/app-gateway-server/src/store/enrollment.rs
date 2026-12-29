//! The node's private setup pipe can read the effective binding and arm a
//! first invitation. Nothing here can replace a live offer or reset an admin.
use super::{Backend, Store, StoreError};
use ever_one_app_gateway_core::{Profile, Reach, Settings};
use ever_one_crypto::es256::Es256PublicKey;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const TABLE: &str = "gtw_enrollment";
#[cfg(test)]
mod tests;

/// Public pins together with the private state of the initial offer. This
/// response travels only on the inherited pipe of the process that installed it.
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Admission {
    /// No active offer exists.
    Unclaimed,
    /// An invitation has not yet been consumed.
    Offered {
        /// SHA-256 of the invitation.
        hash: [u8; 32],
        /// Deadline in Unix seconds.
        expires_at: i64,
    },
    /// Recovery is now local to the administrator.
    Claimed,
}

/// An enrolled gateway running against its original node file.
#[derive(Clone)]
pub struct Enrollment {
    /// Pause accepting new events while the host ends every session.
    pub(crate) access: Arc<tokio::sync::RwLock<()>>,
    pub(crate) home: String,
    pool: SqlitePool,
    binding: Value,
    pub(crate) fingerprint: String,
    claimed: Arc<AtomicBool>,
}

impl Store {
    /// Check whether an ordinary invocation would bypass the setup interlock.
    /// # Errors
    /// The store could not answer.
    pub async fn enrolled(&self) -> Result<bool, StoreError> {
        let Backend::Sqlite(pool) = &self.0 else {
            return Ok(false);
        };
        Ok(sqlx::query("SELECT one FROM gtw_enrollment")
            .fetch_optional(pool)
            .await?
            .is_some())
    }

    /// Bind one file to one authenticated node. Reopening must reproduce all
    /// identity pins, including the control key generated inside the gateway.
    /// # Errors
    /// A pin changed, a different backend was supplied or storage failed.
    pub async fn enroll(
        &self,
        settings: &Settings,
        control: &Value,
    ) -> Result<Enrollment, StoreError> {
        let Backend::Sqlite(pool) = &self.0 else {
            return Err(StoreError::Form(TABLE));
        };
        let key = Value::Object(settings.pin.key.clone());
        let fingerprint = public_pin(&key)?;
        if settings.reach != Reach::Node
            || settings.profile != Profile::Web
            || !settings.entry.local_socket
            || !settings.entry.ranges.is_empty()
            || public_pin(control)? == fingerprint
        {
            return Err(StoreError::Form(TABLE));
        }
        let binding = json!({"workspace":settings.workspace,"gateway":settings.gateway,"home":settings.home,
                              "pin":settings.pin,"control":control});
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        // Never retrofit initial administrator setup onto an existing installation.
        sqlx::query("INSERT INTO gtw_enrollment(one,binding) SELECT 1,$1 \
                       WHERE NOT EXISTS (SELECT 1 FROM gtw_policy) AND NOT EXISTS (SELECT 1 FROM gtw_sessions) \
                       ON CONFLICT(one) DO NOTHING").bind(binding.to_string()).execute(&mut *tx).await?;
        let stored: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT binding,person FROM gtw_enrollment WHERE one=1")
                .fetch_optional(&mut *tx)
                .await?;
        let (original, person) = stored.ok_or(StoreError::Form(TABLE))?;
        if serde_json::from_str::<Value>(&original).ok().as_ref() != Some(&binding) {
            return Err(StoreError::Form(TABLE));
        }
        tx.commit().await?;
        Ok(Enrollment {
            access: Arc::default(),
            home: settings.home.clone(),
            pool: pool.clone(),
            binding,
            fingerprint,
            claimed: Arc::new(AtomicBool::new(person.is_some())),
        })
    }
}

// The inherited channel only ever returns canonical public data. Reject
// unknown JWK extensions, private coordinates and arbitrary key identifiers.
fn public_pin(value: &Value) -> Result<String, StoreError> {
    let key = Es256PublicKey::from_jwk(value).ok_or(StoreError::Form(TABLE))?;
    let id = key.thumbprint();
    if key.jwk(&id) != *value {
        return Err(StoreError::Form(TABLE));
    }
    Ok(id)
}

impl Enrollment {
    /// The public effective configuration, never a request supplied by a caller.
    #[must_use]
    pub const fn binding(&self) -> &Value {
        &self.binding
    }

    pub(crate) fn claimed(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
    }
    pub(crate) fn unlock(&self) {
        self.claimed.store(true, Ordering::Release);
    }

    /// Read the durable status of the first claim.
    /// # Errors
    /// State could not be checked.
    pub async fn observe(&self, now: i64) -> Result<Admission, StoreError> {
        let _active = self.access.read().await;
        let (person, offer, expires): (Option<String>, Option<Vec<u8>>, Option<i64>) =
            sqlx::query_as("SELECT person,offer,expires FROM gtw_enrollment WHERE one=1")
                .fetch_one(&self.pool)
                .await?;
        if person.is_some() {
            self.unlock();
            return Ok(Admission::Claimed);
        }
        if let (Some(bytes), Some(expires_at)) = (offer, expires)
            && expires_at > now
        {
            let hash = bytes.try_into().map_err(|_| StoreError::Form(TABLE))?;
            return Ok(Admission::Offered { hash, expires_at });
        }
        Ok(Admission::Unclaimed)
    }

    /// Arm one offer after signed policy installation. Retrying the identical
    /// operation is harmless, including at a lost response boundary.
    /// # Errors
    /// The gateway refused this transition or its store is unavailable.
    pub async fn arm(&self, hash: [u8; 32], expires: i64, now: i64) -> Result<(), StoreError> {
        let _active = self.access.read().await;
        if expires <= now || expires > now.saturating_add(3600) || hash == [0; 32] {
            return Err(StoreError::Changed);
        }
        let changed = sqlx::query(
            "UPDATE gtw_enrollment SET offer=$1,expires=$2 WHERE one=1 AND person IS NULL AND reset_at IS NULL \
            AND (offer IS NULL OR expires<=$3 OR (offer=$1 AND expires=$2)) \
            AND EXISTS (SELECT 1 FROM gtw_policy WHERE one=1)",
        )
        .bind(&hash[..])
        .bind(expires)
        .bind(now)
        .execute(&self.pool)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(StoreError::Changed);
        }
        Ok(())
    }

    /// Called only by the authenticated Linux host-owner socket while it
    /// holds the event interlock exclusively. No reset enters the startup
    /// pipe. A lost response keeps the reset pending until the link expires.
    #[cfg(target_os = "linux")]
    pub(crate) async fn reset(
        &self,
        hash: [u8; 32],
        now: i64,
        request: &str,
    ) -> Result<(), StoreError> {
        if hash == [0; 32] || now <= 0 {
            return Err(StoreError::Changed);
        }
        let seconds = now / 1000;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // Check before touching any existing session. A second owner request
        // must never replace a live recovery link or claim a fresh server.
        let one = sqlx::query(
            "SELECT one FROM gtw_enrollment WHERE one=1 AND \
            (person IS NOT NULL OR (reset_at IS NOT NULL AND expires<=$1 AND offer<>$2))",
        )
        .bind(seconds)
        .bind(&hash[..])
        .fetch_optional(&mut *tx)
        .await?;
        if one.is_none() {
            return Err(StoreError::Changed);
        }
        // The small replay cache includes signed control orders. Preserve
        // those entries. Only end home and app sessions and browser handoffs.
        for sql in [
            "DELETE FROM gtw_sessions",
            "DELETE FROM gtw_once WHERE kind='handoff'",
            "DELETE FROM gtw_recovery",
        ] {
            sqlx::query(sql).execute(&mut *tx).await?;
        }
        sqlx::query(
            "UPDATE gtw_enrollment SET person=NULL,consumed=NULL,offer=$1,expires=$2,reset_at=$3,\
            recovery_since=NULL,recovery_attempts=0 WHERE one=1",
        )
        .bind(&hash[..])
        .bind(seconds.saturating_add(3600))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO gtw_audit(at,request,who,action,admin_by_group) \
            VALUES($1,$2,'host-root','admin.recover.host',0)",
        )
        .bind(now)
        .bind(request)
        .execute(&mut *tx)
        .await?;
        // Refuse access even if the outcome of COMMIT cannot be obtained.
        self.claimed.store(false, Ordering::Release);
        tx.commit().await?;
        Ok(())
    }
}
