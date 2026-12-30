//! Local data bindings for a single development App. No account or provider
//! credentials. Mount only on a private listener under the preview owner.
mod sql;
mod store;
pub use sql::Database;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const MAX_METADATA: usize = 1024;
const MAX_VALUE: usize = 1024 * 1024;
const RATE: usize = 1000;
const KEY_SIZE: usize = 512;
const DOMAIN: &[u8] = b"ever-one.local-needs.v1";

/// S1 needs actually implemented in the development worker profile.
#[must_use]
pub fn offered() -> Value {
    json!({"sql":{"available":true,"engines":["sqlite"],"versions":{"sqlite":rusqlite::version()},"extensions":{"sqlite":[]}},
        "keyValue":{"available":true,"options":{"consistency":["eventual","strong"]},
        "limits":{"keyBytes":KEY_SIZE,"valueBytes":MAX_VALUE,"metadataBytes":MAX_METADATA,"operationsPerSecond":RATE}}})
}

/// A single running preview. Discard its transport key when it stops.
pub struct Local {
    db: sqlx::SqlitePool,
    credentials: String,
    rates: BTreeMap<String, Mutex<VecDeque<Instant>>>,
    slots: Semaphore,
    databases: BTreeMap<String, sql::Handle>,
}

impl Local {
    /// Open an existing private SQLite file, allowing only the declared namespaces.
    ///
    /// # Errors
    /// Fails if the existing database cannot be opened or initialized.
    pub async fn open(
        file: &std::path::Path,
        names: &[String],
        secret: String,
    ) -> sqlx::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            db: store::open(file).await?,
            credentials: secret,
            rates: names
                .iter()
                .map(|n| (n.clone(), Mutex::default()))
                .collect(),
            slots: Semaphore::new(8),
            databases: BTreeMap::new(),
        }))
    }

    /// Apply additive migrations once before accepting worker traffic.
    /// No new privileges or databases can be added to a running worker.
    ///
    /// # Errors
    /// Fails if the listener has started, a binding collides, the applied
    /// history differs, or the database cannot apply all pending files.
    pub async fn prepare(
        local: &mut Arc<Self>,
        databases: Vec<Database>,
    ) -> std::result::Result<(), &'static str> {
        let local = Arc::get_mut(local).ok_or("local binding listener already started")?;
        for db in databases {
            let name = db.name.clone();
            if local.rates.contains_key(&name) {
                return Err("duplicate binding");
            }
            let connection=tokio::task::spawn_blocking(move ||sql::Engine::open(db))
                .await.map_err(|_|"database task unavailable")?
                .map_err(|error|match error {
                    Fault::Conflict=>"applied SQLite migrations changed. Restore the original files and append new migrations",
                    _=>"could not open the local SQLite database or apply its migrations. Use one CREATE TABLE or CREATE INDEX per file",
                })?;
            local.databases.insert(name.clone(), connection);
            local.rates.insert(name, Mutex::default());
        }
        Ok(())
    }

    /// Inject this value at the transport, never into App code or environment.
    #[must_use]
    pub fn transport_key(&self) -> String {
        ever_one_crypto::hmac_sha256_hex(self.credentials.as_bytes(), DOMAIN)
    }

    /// Endpoints for the private worker socket. No implicit default namespace.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/v1/bindings/limits", get(limits))
            .route("/v1/{name}/{operation}", post(request))
            .with_state(self.clone())
    }

    /// Reclaim expired rows periodically. Reads enforce expiry independently.
    pub async fn sweep(&self) {
        loop {
            let _ = store::sweep(&self.db, now()).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }

    /// Check the per-run key when attaching an additional preview-only handler to the same socket.
    #[must_use]
    pub fn authenticates(&self, headers: &HeaderMap) -> bool {
        self.authenticate(headers).is_ok()
    }

    fn authenticate(&self, headers: &HeaderMap) -> Result<()> {
        let value = headers
            .get("x-ever-binding")
            .and_then(|v| v.to_str().ok())
            .ok_or(Fault::Denied)?;
        if !ever_one_crypto::hmac_sha256_verify(self.credentials.as_bytes(), DOMAIN, value) {
            return Err(Fault::Denied);
        }
        Ok(())
    }

    fn charge(&self, name: &str) -> Result<()> {
        let mut times = self
            .rates
            .get(name)
            .ok_or(Fault::Denied)?
            .lock()
            .map_err(|_| Fault::Storage)?;
        let time = Instant::now();
        while times
            .front()
            .is_some_and(|t| time.duration_since(*t) >= Duration::from_secs(1))
        {
            times.pop_front();
        }
        if times.len() >= RATE {
            return Err(Fault::Busy("kv.operationsPerSecond"));
        }
        times.push_back(time);
        Ok(())
    }
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

async fn limits(State(local): State<Arc<Local>>, headers: HeaderMap) -> Result<Json<Value>> {
    local.authenticate(&headers)?;
    Ok(Json(
        json!({"kv":{"keyBytes":KEY_SIZE,"valueBytes":MAX_VALUE,"metadataBytes":MAX_METADATA,
        "ttlSeconds":60,"listKeys":1000,"getManyKeys":100,"operationsPerSecond":RATE}}),
    ))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Options {
    key: Option<String>,
    prefix: Option<String>,
    cursor: Option<String>,
    limit: Option<u32>,
    expiration_ttl: Option<i64>,
    expiration: Option<i64>,
    if_version: Option<i64>,
    #[serde(default)]
    metadata: Value,
}

fn check_key(key: &str) -> Result<()> {
    if key.is_empty() || key.contains('\0') {
        return Err(Fault::Invalid);
    }
    if key.len() > KEY_SIZE {
        return Err(Fault::Limit("kv.keyBytes"));
    }
    Ok(())
}

impl Options {
    fn key(&self) -> Result<&str> {
        let key = self.key.as_deref().ok_or(Fault::Invalid)?;
        check_key(key)?;
        Ok(key)
    }

    fn parse(headers: &HeaderMap, op: &str) -> Result<Self> {
        let field = headers.get("x-ever-options").ok_or(Fault::Invalid)?;
        if field.len() > 8192 {
            return Err(Fault::Limit("kv.optionsBytes"));
        }
        let bytes = B64.decode(field).map_err(|_| Fault::Invalid)?;
        let opts: Self = serde_json::from_slice(&bytes).map_err(|_| Fault::Invalid)?;
        if (op != "put"
            && (opts.expiration.is_some()
                || opts.expiration_ttl.is_some()
                || opts.if_version.is_some()
                || !opts.metadata.is_null()))
            || (op == "list" && opts.key.is_some())
            || (op != "list"
                && (opts.prefix.is_some() || opts.limit.is_some() || opts.cursor.is_some()))
        {
            return Err(Fault::Invalid);
        }
        Ok(opts)
    }
}

async fn request(
    State(local): State<Arc<Local>>,
    Path((binding, op)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    local.authenticate(&headers)?;
    local.charge(&binding)?;
    let _slot = local
        .slots
        .try_acquire()
        .map_err(|_| Fault::Busy("kv.concurrent"))?;
    if let Some(engine) = local.databases.get(&binding) {
        if op != "query" {
            return Err(Fault::Denied);
        }
        let bytes = tokio::time::timeout(Duration::from_secs(5), to_bytes(body, MAX_VALUE))
            .await
            .map_err(|_| Fault::Invalid)?
            .map_err(|_| Fault::Limit("sql.requestBytes"))?;
        let commands = serde_json::from_slice(&bytes).map_err(|_| Fault::Invalid)?;
        let db = engine.clone();
        let body = tokio::task::spawn_blocking(move || {
            db.try_lock()
                .map_err(|_| Fault::Busy("sql.concurrent"))?
                .run(commands)
        })
        .await
        .map_err(|_| Fault::Storage)??;
        return Ok(([("content-type", "application/json")], body).into_response());
    }
    let opts = Options::parse(&headers, &op)?;
    let bound = if op == "put" { MAX_VALUE } else { 0 };
    let bytes = tokio::time::timeout(Duration::from_secs(5), to_bytes(body, bound))
        .await
        .map_err(|_| Fault::Invalid)?
        .map_err(|_| Fault::Limit("kv.valueBytes"))?;
    let db = &local.db;
    match op.as_str() {
        "get" => {
            let (value, info) = store::get(db, &binding, opts.key()?, now()).await?;
            Ok(([("x-ever-meta", B64.encode(info.to_string()))], value).into_response())
        }
        "put" => {
            let version = store::put(db, &binding, &opts, &bytes, now()).await?;
            Ok(Json(json!({"version":version})).into_response())
        }
        "delete" => {
            store::delete(db, &binding, opts.key()?).await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        "list" => Ok(Json(store::list(db, &binding, &opts, now()).await?).into_response()),
        _ => Err(Fault::Invalid),
    }
}

type Result<T> = std::result::Result<T, Fault>;

#[derive(Debug, PartialEq, Eq)]
enum Fault {
    Denied,
    Missing,
    Invalid,
    Conflict,
    Storage,
    Limit(&'static str),
    Busy(&'static str),
}

impl From<sqlx::Error> for Fault {
    fn from(err: sqlx::Error) -> Self {
        if err
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref()
            == Some("13")
        {
            return Self::Limit("kv.databasePages");
        }
        Self::Storage
    }
}

impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        let (code, title) = match self {
            Self::Denied => (StatusCode::FORBIDDEN, "denied"),
            Self::Missing => (StatusCode::NOT_FOUND, "missing"),
            Self::Invalid => (StatusCode::BAD_REQUEST, "invalid_options"),
            Self::Storage => (StatusCode::SERVICE_UNAVAILABLE, "storage"),
            Self::Conflict => (StatusCode::CONFLICT, "version_conflict"),
            Self::Busy(_) => (StatusCode::TOO_MANY_REQUESTS, "busy"),
            Self::Limit(_) => (StatusCode::PAYLOAD_TOO_LARGE, "limit"),
        };
        let mut problem = json!({"status":code.as_u16(),"title":title});
        if let Self::Busy(k) | Self::Limit(k) = self {
            problem["limit"] = json!(k);
        }
        (
            code,
            [("content-type", "application/problem+json")],
            Json(problem),
        )
            .into_response()
    }
}
