//! Private per-binding SQLite. Only the host controls transactions, schema and
//! migration receipts. SQLite authorizes the compiled statement, including
//! implicit actions, independently of any publisher-side checks.
use super::{Fault, Result};
use rusqlite::{
    Batch, Connection, OpenFlags,
    config::DbConfig,
    fallible_iterator::FallibleIterator as _,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    params, params_from_iter,
    types::{Value as Param, ValueRef},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, Ordering},
};

#[cfg(test)]
mod tests;

/// Immutable inputs from the same bounded snapshot as the worker.
pub struct Database {
    /// Validated worker binding name.
    pub name: String,
    /// Host-selected, private file. None means a fresh in-memory test.
    pub path: Option<PathBuf>,
    /// Ordered filename and exact UTF-8 bytes of each additive migration.
    pub migrations: Vec<(String, String)>,
}

impl Database {
    /// Check the entire ordered schema in a fresh database. This never opens
    /// the developer's data file or invokes an App process.
    ///
    /// # Errors
    /// A step is unsafe, malformed, too expensive or incompatible with an
    /// earlier step.
    pub fn check(migrations: &[(String, String)]) -> std::result::Result<(), &'static str> {
        Engine::open(Self { name: String::new(), path: None, migrations:migrations.to_vec() })
            .map(|_|())
            .map_err(|_|"migration_mark: expected one additive SQLite CREATE TABLE or CREATE INDEX per migration")
    }
}

pub(super) type Handle = Arc<Mutex<Engine>>;
pub(super) struct Engine {
    conn: Connection,
    mode: Arc<AtomicU8>,
}

const INTERNAL: u8 = 0;
const SCHEMA: u8 = 1;
const APP: u8 = 2;
const MAX_ROWS: usize = 1000;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_SQL: i32 = 64 * 1024;
const LEDGER: &str = "__ever_migrations";

/// Allow a narrow set of SQLite operations. No extension loading, files,
/// PRAGMAs, temp schemas, virtual tables, views or application DDL.
fn allowed(mode: u8, ctx: AuthContext<'_>) -> bool {
    use AuthAction as A;
    if mode == INTERNAL {
        return true;
    }
    if ctx.accessor.is_some() || ctx.database_name.is_some_and(|db| db != "main") {
        return false;
    }
    let table = |name: &str| {
        !name.eq_ignore_ascii_case(LEDGER) && !name.to_ascii_lowercase().starts_with("sqlite_")
    };
    match ctx.action {
        A::Select => mode == APP,
        A::Read { table_name, .. } => {
            table(table_name) || mode == SCHEMA && table_name == "sqlite_master"
        }
        A::Insert { table_name } | A::Update { table_name, .. } => match mode {
            APP => table(table_name),
            SCHEMA => table_name == "sqlite_master",
            _ => false,
        },
        A::Delete { table_name } => mode == APP && table(table_name),
        A::CreateTable { table_name } | A::CreateIndex { table_name, .. } => {
            mode == SCHEMA && table(table_name)
        }
        A::Reindex { index_name } => mode == SCHEMA && table(index_name),
        A::Function { function_name } => matches!(
            function_name.to_ascii_lowercase().as_str(),
            "abs"
                | "avg"
                | "coalesce"
                | "count"
                | "date"
                | "datetime"
                | "group_concat"
                | "hex"
                | "ifnull"
                | "instr"
                | "julianday"
                | "length"
                | "like"
                | "lower"
                | "ltrim"
                | "max"
                | "min"
                | "nullif"
                | "replace"
                | "round"
                | "rtrim"
                | "strftime"
                | "substr"
                | "sum"
                | "time"
                | "total"
                | "trim"
                | "typeof"
                | "unixepoch"
                | "upper"
                | "current_timestamp"
                | "current_date"
                | "current_time"
        ),
        _ => false,
    }
}

impl From<rusqlite::Error> for Fault {
    fn from(_: rusqlite::Error) -> Self {
        // Never reflect SQL, paths, values or SQLite diagnostic text.
        Self::Invalid
    }
}

fn budget(conn: &mut Connection) -> Result<()> {
    let mut remaining = 2000_u32;
    conn.progress_handler(
        1000,
        Some(move || {
            remaining = remaining.saturating_sub(1);
            remaining == 0
        }),
    )?;
    Ok(())
}

impl Engine {
    pub(super) fn open(db: Database) -> Result<Handle> {
        let mut conn = match db.path {
            Some(path) => Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?,
            None => Connection::open_in_memory()?,
        };
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)?;
        for (limit, value) in [
            (Limit::SQLITE_LIMIT_ATTACHED, 0),
            (Limit::SQLITE_LIMIT_LENGTH, 262_144),
            (Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL),
            (Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 100),
            (Limit::SQLITE_LIMIT_EXPR_DEPTH, 64),
            (Limit::SQLITE_LIMIT_COLUMN, 64),
            (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 8),
            (Limit::SQLITE_LIMIT_VDBE_OP, 25000),
            (Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 512),
            (Limit::SQLITE_LIMIT_TRIGGER_DEPTH, 8),
        ] {
            conn.set_limit(limit, value)?;
        }
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;
            PRAGMA max_page_count=4096; PRAGMA busy_timeout=1000;
            CREATE TABLE IF NOT EXISTS __ever_migrations (
                position INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, digest BLOB NOT NULL
            ) STRICT;",
        )?;
        let mode = Arc::new(AtomicU8::new(INTERNAL));
        let current = mode.clone();
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if allowed(current.load(Ordering::Relaxed), ctx) {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }))?;
        budget(&mut conn)?;
        let tx = conn.transaction()?;
        let applied = tx
            .prepare("SELECT path,digest FROM __ever_migrations ORDER BY position")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if applied.len() > db.migrations.len()
            || db.migrations.len() > 128
            || db.migrations.windows(2).any(|pair| pair[0].0 >= pair[1].0)
        {
            return Err(Fault::Conflict);
        }
        for (i, (path, sql)) in db.migrations.iter().enumerate() {
            let hash = Sha256::digest(sql.as_bytes()).to_vec();
            if let Some((old, digest)) = applied.get(i) {
                if old != path || *digest != hash {
                    return Err(Fault::Conflict);
                }
                continue;
            }
            if sql.to_ascii_lowercase().contains(LEDGER) {
                return Err(Fault::Invalid);
            }
            mode.store(SCHEMA, Ordering::Relaxed);
            let result = schema(&tx, sql);
            mode.store(INTERNAL, Ordering::Relaxed);
            result?;
            tx.execute(
                "INSERT INTO __ever_migrations(path,digest) VALUES (?1,?2)",
                params![path, hash],
            )?;
        }
        tx.commit()?;
        Ok(Arc::new(Mutex::new(Self { conn, mode })))
    }

    pub(super) fn run(&mut self, commands: Vec<Query>) -> Result<Vec<u8>> {
        if commands.is_empty() || commands.len() > 32 {
            return Err(Fault::Invalid);
        }
        budget(&mut self.conn)?;
        let tx = self.conn.transaction()?;
        self.mode.store(APP, Ordering::Relaxed);
        let mut remaining = MAX_BYTES;
        let result = commands
            .into_iter()
            .map(|command| query(&tx, command, &mut remaining))
            .collect::<Result<Vec<_>>>();
        self.mode.store(INTERNAL, Ordering::Relaxed);
        let body = serde_json::to_vec(&result?).map_err(|_| Fault::Invalid)?;
        if body.len() > MAX_BYTES {
            return Err(Fault::Limit("sql.responseBytes"));
        }
        tx.commit()?;
        Ok(body)
    }
}

fn single<'a>(conn: &'a Connection, sql: &str) -> Result<rusqlite::Statement<'a>> {
    let mut batch = Batch::new(conn, sql);
    let stmt = batch.next()?.ok_or(Fault::Invalid)?;
    if batch.next()?.is_some() || stmt.is_explain() != 0 {
        return Err(Fault::Invalid);
    }
    Ok(stmt)
}

fn schema(conn: &Connection, sql: &str) -> Result<()> {
    for (i, line) in sql.lines().enumerate() {
        let marker = line.trim_start().strip_prefix("--").map(|s| {
            s.split_ascii_whitespace()
                .collect::<String>()
                .to_ascii_lowercase()
        });
        if marker.is_some_and(|mark| mark.starts_with("ever:"))
            && !(i == 0 && line == "-- ever: expand")
        {
            return Err(Fault::Invalid);
        }
    }
    // Limit this first development profile to creating tables and ordinary
    // indexes. The authorizer rejects every other schema operation as well.
    let mut words = sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .flat_map(str::split_ascii_whitespace);
    if !words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("CREATE"))
        || !words
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("TABLE") || w.eq_ignore_ascii_case("INDEX"))
    {
        return Err(Fault::Invalid);
    }
    single(conn, sql)?.execute([])?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Query {
    sql: String,
    args: Vec<Value>,
}

fn param(value: Value) -> Result<Param> {
    match value {
        Value::Null => Ok(Param::Null),
        Value::Bool(v) => Ok(Param::Integer(i64::from(v))),
        Value::Number(v) => match v.as_i64() {
            Some(i) if i.unsigned_abs() <= 9_007_199_254_740_991 => Ok(Param::Integer(i)),
            None if v.is_f64() => v.as_f64().map(Param::Real).ok_or(Fault::Invalid),
            _ => Err(Fault::Invalid),
        },
        Value::String(v) => Ok(Param::Text(v)),
        _ => Err(Fault::Invalid),
    }
}

fn query(conn: &Connection, command: Query, remaining: &mut usize) -> Result<Value> {
    let before = conn.total_changes();
    let mut stmt = single(conn, &command.sql)?;
    let names = stmt.column_names().map(str::to_owned).collect::<Vec<_>>();
    let args = command
        .args
        .into_iter()
        .map(param)
        .collect::<Result<Vec<_>>>()?;
    let mut rows = stmt.query(params_from_iter(args))?;
    let mut results = Vec::new();
    while let Some(row) = rows.next()? {
        if results.len() >= MAX_ROWS {
            return Err(Fault::Limit("sql.rows"));
        }
        let mut value = serde_json::Map::new();
        for (index, name) in names.iter().enumerate() {
            let data = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(i) if i.unsigned_abs() <= 9_007_199_254_740_991 => json!(i),
                ValueRef::Real(v) if v.is_finite() => json!(v),
                ValueRef::Text(t) => json!(std::str::from_utf8(t).map_err(|_| Fault::Invalid)?),
                _ => return Err(Fault::Invalid),
            };
            let size = name.len() + data.as_str().map_or(16, str::len);
            *remaining = remaining
                .checked_sub(size)
                .ok_or(Fault::Limit("sql.responseBytes"))?;
            if value.insert(name.clone(), data).is_some() {
                return Err(Fault::Invalid);
            }
        }
        results.push(Value::Object(value));
    }
    let changes = conn.total_changes().saturating_sub(before);
    Ok(json!({"success":true,"results":results,"meta":{"changes":changes}}))
}
