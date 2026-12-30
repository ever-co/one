//! One file per folder and App, one namespace per declared binding.
use super::{Fault, MAX_METADATA, Options, Result, check_key};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde_json::{Value, json};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous},
};
use std::{path::Path, time::Duration};

pub(super) async fn open(file: &Path) -> sqlx::Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(file)
        .synchronous(SqliteSynchronous::Full)
        .pragma("trusted_schema", "OFF")
        .pragma("max_page_count", "16384")
        .busy_timeout(Duration::from_secs(2));
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        // A test store lives for the full gateway run, including idle periods.
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts)
        .await?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS entries (
            binding TEXT NOT NULL, name TEXT NOT NULL, body BLOB NOT NULL,
            metadata TEXT NOT NULL, expiration INTEGER, revision INTEGER NOT NULL,
            PRIMARY KEY(binding,name)
        ) STRICT, WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS expired ON entries(expiration) WHERE expiration IS NOT NULL;
        CREATE TABLE IF NOT EXISTS clock (id INTEGER PRIMARY KEY CHECK(id=1), revision INTEGER NOT NULL) STRICT;
        INSERT OR IGNORE INTO clock VALUES(1,0);"
    ).execute(&db).await?;
    Ok(db)
}

pub(super) async fn sweep(db: &SqlitePool, now: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM entries WHERE expiration<=?")
        .bind(now)
        .execute(db)
        .await?;
    Ok(())
}

pub(super) async fn get(
    db: &SqlitePool,
    binding: &str,
    key: &str,
    now: i64,
) -> Result<(Vec<u8>, Value)> {
    let (body, version, expiration, meta): (Vec<u8>, i64, Option<i64>, String) = sqlx::query_as(
        "SELECT body,revision,expiration,metadata FROM entries
        WHERE binding=? AND name=? AND (expiration IS NULL OR expiration>?)",
    )
    .bind(binding)
    .bind(key)
    .bind(now)
    .fetch_optional(db)
    .await?
    .ok_or(Fault::Missing)?;
    let metadata: Value = serde_json::from_str(&meta).map_err(|_| Fault::Storage)?;
    Ok((
        body,
        json!({"version":version,"expiration":expiration,"metadata":metadata}),
    ))
}

fn expires(opts: &Options, now: i64) -> Result<Option<i64>> {
    let ttl = match (opts.expiration_ttl, opts.expiration) {
        (None, None) => return Ok(None),
        (Some(t), None) => t,
        (None, Some(end)) => end.checked_sub(now).ok_or(Fault::Invalid)?,
        _ => return Err(Fault::Invalid),
    };
    if ttl < 60 {
        return Err(Fault::Limit("kv.ttlSeconds"));
    }
    now.checked_add(ttl)
        .filter(|n| *n <= 9_007_199_254_740_991)
        .map(Some)
        .ok_or(Fault::Invalid)
}

pub(super) async fn put(
    db: &SqlitePool,
    binding: &str,
    opts: &Options,
    bytes: &[u8],
    now: i64,
) -> Result<i64> {
    let key = opts.key()?;
    let metadata = opts.metadata.to_string();
    if metadata.len() > MAX_METADATA {
        return Err(Fault::Limit("kv.metadataBytes"));
    }
    let expiration = expires(opts, now)?;
    // The test, revision allocation and write must serialize even across two
    // concurrent requests. Never reuse a revision after expiration or delete.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(expected) = opts.if_version {
        let version:Option<i64>=sqlx::query_scalar(
            "SELECT revision FROM entries WHERE binding=? AND name=? AND (expiration IS NULL OR expiration>?)")
            .bind(binding).bind(key).bind(now).fetch_optional(&mut *tx).await?;
        if expected != version.unwrap_or(0) {
            return Err(Fault::Conflict);
        }
    }
    let version: i64 =
        sqlx::query_scalar("UPDATE clock SET revision=revision+1 WHERE id=1 RETURNING revision")
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO entries(binding,name,body,metadata,expiration,revision) VALUES(?,?,?,?,?,?)
        ON CONFLICT(binding,name) DO UPDATE SET body=excluded.body,metadata=excluded.metadata,
        expiration=excluded.expiration,revision=excluded.revision",
    )
    .bind(binding)
    .bind(key)
    .bind(bytes)
    .bind(metadata)
    .bind(expiration)
    .bind(version)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(version)
}

pub(super) async fn delete(db: &SqlitePool, binding: &str, key: &str) -> Result<()> {
    sqlx::query("DELETE FROM entries WHERE binding=? AND name=?")
        .bind(binding)
        .bind(key)
        .execute(db)
        .await?;
    Ok(())
}

pub(super) async fn list(
    db: &SqlitePool,
    binding: &str,
    opts: &Options,
    now: i64,
) -> Result<Value> {
    let prefix = opts.prefix.as_deref().unwrap_or("");
    if !prefix.is_empty() {
        check_key(prefix)?;
    }
    let after = match &opts.cursor {
        None => String::new(),
        Some(s) => {
            let decoded = B64.decode(s).map_err(|_| Fault::Invalid)?;
            let name = String::from_utf8(decoded).map_err(|_| Fault::Invalid)?;
            check_key(&name)?;
            if !name.starts_with(prefix) {
                return Err(Fault::Invalid);
            }
            name
        }
    };
    let limit = opts.limit.unwrap_or(1000);
    if !(1..=1000).contains(&limit) {
        return Err(Fault::Limit("kv.listKeys"));
    }
    // COLLATE BINARY with literal prefixes. Percent and underscore are ordinary keys.
    let rows = sqlx::query_as::<_, (String, i64, Option<i64>, String)>(
        "SELECT name,revision,expiration,metadata FROM entries
        WHERE binding=? AND name>? AND name>=? AND substr(name,1,length(?))=?
        AND (expiration IS NULL OR expiration>?) ORDER BY name LIMIT ?",
    )
    .bind(binding)
    .bind(after)
    .bind(prefix)
    .bind(prefix)
    .bind(prefix)
    .bind(now)
    .bind(i64::from(limit) + 1)
    .fetch_all(db)
    .await?;
    let complete = rows.len() <= limit as usize;
    let mut keys = Vec::new();
    let mut cursor = None;
    for (name, version, expiration, meta) in rows {
        if keys.len() == limit as usize {
            break;
        }
        let metadata: Value = serde_json::from_str(&meta).map_err(|_| Fault::Storage)?;
        cursor = Some(B64.encode(name.as_bytes()));
        keys.push(
            json!({"name":name,"metadata":metadata,"version":version,"expiration":expiration}),
        );
    }
    if complete {
        cursor = None;
    }
    Ok(json!({"keys":keys,"cursor":cursor,"list_complete":complete}))
}
