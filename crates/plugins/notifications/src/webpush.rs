//! A person's browsers (spec 038 / H17). A browser that subscribes is a
//! personal channel of kind `webpush`: `account_id` is the person's, `config` holds its push
//! service `endpoint`, its floor (`min_severity`, critical by default) and its `label`, and the
//! subscription's keys (`p256dh`, `auth`) are its sealed secret fields (`notify:<id>`). Subscribing
//! the same endpoint again updates the device (and moves it to whoever subscribed last); a person
//! has at most [`DEVICES_MAX`]. A push service's 404 or 410 removes the device.
//!
//! The installation has one VAPID key pair (Q-H17-5), made the first time it is needed and
//! kept in `p_notifications.vapid` with its PKCS#8 sealed (`notify:vapid:<id>`). Every send to a
//! device is handed it with the subject: `ONE_VAPID_SUBJECT`, else the console's URL.
//!
//! `GET /v1/notifications/webpush` answers the public key a browser subscribes with and the
//! person's devices; `POST` subscribes (the browser's `PushSubscription` JSON, with an optional
//! `label` and `min_severity`); `DELETE /v1/notifications/webpush/{id}` removes one.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use axum::Json;
use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ever_one_core::OneError;
use ever_one_crypto::Sealer;
use ever_one_db::PgPool;
use ever_one_http_api::{ApiError, ApiResult, SignedIn};
use ever_one_notify_api::{NotifyChannels, ResolvedConfig, Severity};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row as _;

use crate::{db, upstream};

/// The kind of a device.
pub(crate) const KIND: &str = "webpush";

/// Why a removed device is disabled: its push service answered 404 or 410.
pub(crate) const GONE: &str = "the browser ended its subscription";

/// How many devices a person may have.
const DEVICES_MAX: i64 = 20;

/// The advisory lock under which the installation's key is made once.
const MAKING: &str = "notifications.vapid";

/// An uncompressed P-256 point's length.
const POINT_LEN: usize = 65;

/// A device's floor (`min_severity`): critical when it names none, or none known.
pub(crate) fn floor_of(name: Option<&str>) -> Severity {
    match name {
        Some("info") => Severity::Info,
        Some("success") => Severity::Success,
        Some("warning") => Severity::Warning,
        _ => Severity::Critical,
    }
}

/// The installation's VAPID key, opened: its public point and its PKCS#8, base64url.
#[derive(Clone)]
pub(crate) struct Vapid {
    pub(crate) public: String,
    private: String,
}

/// The installation's VAPID key as sends need it: read (or made) once, with its subject.
#[derive(Clone)]
pub(crate) struct Keys {
    pool: PgPool,
    sealer: Arc<Sealer>,
    subject: String,
    held: Arc<OnceLock<Vapid>>,
}

fn aad(id: &str) -> String {
    format!("notify:vapid:{id}")
}

fn crypto(e: impl std::fmt::Display) -> OneError {
    OneError::internal(e.to_string())
}

impl Keys {
    pub(crate) fn new(pool: PgPool, sealer: Arc<Sealer>, subject: String) -> Self {
        Self {
            pool,
            sealer,
            subject,
            held: Arc::default(),
        }
    }

    /// The key: from memory, else from the table, else made (once, under an advisory lock).
    pub(crate) async fn vapid(&self) -> Result<Vapid, OneError> {
        if let Some(held) = self.held.get() {
            return Ok(held.clone());
        }
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(MAKING)
            .execute(&mut *tx)
            .await
            .map_err(upstream)?;
        let found: Option<(String, String, String)> = sqlx::query_as(
            "SELECT id, public_key, private_sealed FROM p_notifications.vapid
              WHERE active ORDER BY id LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(upstream)?;
        let vapid = if let Some((id, public, sealed)) = found {
            Vapid {
                public,
                private: B64.encode(self.sealer.open(&sealed, &aad(&id)).map_err(crypto)?),
            }
        } else {
            let (pkcs8, pem) = ever_one_crypto::ecdsa::generate_p256().map_err(crypto)?;
            let (_, der) = ever_one_crypto::pem_to_der(&pem).map_err(crypto)?;
            let point = der
                .get(der.len().saturating_sub(POINT_LEN)..)
                .filter(|p| p.len() == POINT_LEN && p[0] == 4)
                .ok_or_else(|| OneError::internal("a P-256 key without its point"))?;
            let id = format!("vpk_{}", ulid::Ulid::new().to_string().to_lowercase());
            let public = B64.encode(point);
            sqlx::query(
                "INSERT INTO p_notifications.vapid (id, public_key, private_sealed, active)
                 VALUES ($1, $2, $3, true)",
            )
            .bind(&id)
            .bind(&public)
            .bind(self.sealer.seal(&pkcs8, &aad(&id)).map_err(crypto)?)
            .execute(&mut *tx)
            .await
            .map_err(upstream)?;
            Vapid {
                public,
                private: B64.encode(&pkcs8),
            }
        };
        tx.commit().await.map_err(upstream)?;
        let _ = self.held.set(vapid.clone());
        Ok(vapid)
    }

    /// A device's configuration with the installation's key and subject added, for one send.
    pub(crate) async fn add_to(
        &self,
        mut config: ResolvedConfig,
    ) -> Result<ResolvedConfig, OneError> {
        let vapid = self.vapid().await?;
        if let Some(map) = config.config.as_object_mut() {
            map.insert("vapid_public".into(), vapid.public.into());
            map.insert("vapid_subject".into(), self.subject.clone().into());
        }
        config.secrets.insert("vapid_private".into(), vapid.private);
        Ok(config)
    }
}

/// What the device endpoints need; `None` when the router's registries are not composed.
#[derive(Clone)]
pub(crate) struct Devices {
    pub(crate) channels: NotifyChannels,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) keys: Keys,
}

/// The plugin's HTTP state: the pool (the inbox's endpoints) and the devices'.
#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) pool: PgPool,
    pub(crate) devices: Option<Devices>,
}

impl FromRef<Http> for PgPool {
    fn from_ref(http: &Http) -> Self {
        http.pool.clone()
    }
}

impl Http {
    fn devices(&self) -> ApiResult<&Devices> {
        self.devices
            .as_ref()
            .ok_or_else(|| ApiError::not_configured("Web Push is not set up on this installation"))
    }
}

/// A browser's `PushSubscription` as `toJSON()` gives it, with what the person chose.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Subscribe {
    endpoint: String,
    #[serde(rename = "expirationTime", default)]
    _expiration_time: Option<Value>,
    keys: SubscriptionKeys,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    min_severity: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscriptionKeys {
    p256dh: String,
    auth: String,
}

fn device_of(row: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let created: time::OffsetDateTime = row.try_get("created_at")?;
    Ok(json!({
        "id": row.try_get::<String, _>("id")?,
        "label": row.try_get::<String, _>("name")?,
        "min_severity": row.try_get::<Option<String>, _>("min_severity")?.unwrap_or_else(|| "critical".into()),
        "state": row.try_get::<String, _>("state")?,
        "created_at": created.format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
    }))
}

/// `GET /webpush`: the key to subscribe with, and the person's devices.
pub(crate) async fn list(State(http): State<Http>, signed_in: SignedIn) -> ApiResult<Json<Value>> {
    list_for(&http, &signed_in.account.to_string())
        .await
        .map(Json)
}

/// The key to subscribe with, and `account`'s devices (`notifications.webpush.list`).
pub(crate) async fn list_for(http: &Http, account: &str) -> ApiResult<Value> {
    let devices = http.devices()?;
    let vapid = devices.keys.vapid().await?;
    let rows = sqlx::query(
        "SELECT id, name, config->>'min_severity' AS min_severity, state, created_at
           FROM p_notifications.channels
          WHERE kind = $1 AND account_id = $2 AND state <> 'disabled'
          ORDER BY created_at, id",
    )
    .bind(KIND)
    .bind(account)
    .fetch_all(&http.pool)
    .await
    .map_err(db)?;
    let listed = rows
        .iter()
        .map(device_of)
        .collect::<Result<Vec<_>, _>>()
        .map_err(db)?;
    Ok(json!({ "public_key": vapid.public, "devices": listed }))
}

/// `POST /webpush`: subscribes a browser for the signed-in person (201), or updates the device
/// that has its endpoint (200).
pub(crate) async fn subscribe(
    State(http): State<Http>,
    signed_in: SignedIn,
    Json(body): Json<Subscribe>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (created, device) = subscribe_for(&http, &signed_in.account.to_string(), body).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(device)))
}

/// Subscribes a browser for `account`, or updates the device that has its endpoint: whether it
/// is new, and the device (`notifications.webpush.subscribe`).
pub(crate) async fn subscribe_for(
    http: &Http,
    account: &str,
    body: Subscribe,
) -> ApiResult<(bool, Value)> {
    let devices = http.devices()?;
    let provider = devices
        .channels
        .get(KIND)
        .ok_or_else(|| ApiError::not_configured("Web Push is not set up on this installation"))?;
    let label = body
        .label
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let floor = body.min_severity.unwrap_or_else(|| "critical".into());
    let resolved = ResolvedConfig {
        config: json!({ "endpoint": body.endpoint, "min_severity": floor, "label": label }),
        secrets: BTreeMap::from([
            ("p256dh".to_owned(), body.keys.p256dh),
            ("auth".to_owned(), body.keys.auth),
        ]),
    };
    provider.validate(&resolved).map_err(ApiError::invalid)?;
    let me = account.to_owned();
    let mut tx = http.pool.begin().await.map_err(db)?;
    let existing: Option<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, account_id, state FROM p_notifications.channels
          WHERE kind = $1 AND config->>'endpoint' = $2 FOR UPDATE",
    )
    .bind(KIND)
    .bind(&body.endpoint)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    // Only a device the person holds now is updated without counting.
    if existing.as_ref().is_none_or(|(_, owner, state)| {
        owner.as_deref() != Some(me.as_str()) || state == "disabled"
    }) {
        // A removed device (disabled, out of the person's list) does not count.
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_notifications.channels
              WHERE kind = $1 AND account_id = $2 AND state <> 'disabled'",
        )
        .bind(KIND)
        .bind(&me)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if held >= DEVICES_MAX {
            return Err(ApiError::conflict(format!(
                "a person has at most {DEVICES_MAX} devices: remove one first"
            )));
        }
    }
    let created = existing.is_none();
    let id = existing.map_or_else(
        || format!("nch_{}", ulid::Ulid::new().to_string().to_lowercase()),
        |(id, _, _)| id,
    );
    let sealed = crate::secrets::seal(devices.sealer.as_ref(), &id, &resolved.secrets)?;
    let name = if label.is_empty() {
        "Browser".to_owned()
    } else {
        label
    };
    let row = sqlx::query(
        "INSERT INTO p_notifications.channels
                (id, account_id, kind, name, config, secret_sealed, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $2)
         ON CONFLICT (id) DO UPDATE
            SET account_id = EXCLUDED.account_id, name = EXCLUDED.name,
                config = EXCLUDED.config, secret_sealed = EXCLUDED.secret_sealed,
                state = 'active', failing_since = NULL, disabled_reason = NULL, updated_at = now()
         RETURNING id, name, config->>'min_severity' AS min_severity, state, created_at",
    )
    .bind(&id)
    .bind(&me)
    .bind(KIND)
    .bind(&name)
    .bind(&resolved.config)
    .bind(sealed)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        // Another subscribe of the same endpoint got there first.
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::conflict("this browser is being subscribed already: try again")
        }
        _ => db(e),
    })?;
    tx.commit().await.map_err(db)?;
    Ok((created, device_of(&row).map_err(db)?))
}

/// `DELETE /webpush/{id}`: removes one of the person's devices.
pub(crate) async fn unsubscribe(
    State(http): State<Http>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    unsubscribe_for(&http, &signed_in.account.to_string(), &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Removes one of `account`'s devices (`notifications.webpush.unsubscribe`).
pub(crate) async fn unsubscribe_for(http: &Http, account: &str, id: &str) -> ApiResult<()> {
    let gone = sqlx::query(
        "DELETE FROM p_notifications.channels WHERE id = $1 AND kind = $2 AND account_id = $3",
    )
    .bind(id)
    .bind(KIND)
    .bind(account)
    .execute(&http.pool)
    .await
    .map_err(db)?
    .rows_affected();
    if gone == 0 {
        return Err(ApiError::not_found("no such device"));
    }
    Ok(())
}
