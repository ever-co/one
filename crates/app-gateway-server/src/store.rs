//! The gateway's own store (decision 15): each [`StoreOp`] is one atomic step, with the lines of the audit in
//! the same step. There is no other way to the data, and the SQL is written once for both databases.
//!
//! What cannot be done, for whatever reason, is [`Answered::Away`]. The core never takes that for a yes, so
//! a store that is slow, gone or broken opens no door (decision 20).

mod enrollment;
pub use enrollment::{Admission, Enrollment};
mod steps;

use std::path::Path;
use std::str::FromStr as _;
use std::time::Duration;

use ever_one_app_gateway_core::{Answered, AuditLine, Millis, StoreOp};
use sqlx::Connection as _;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteSynchronous,
};

use crate::link::ControlKey;
use crate::vault::{Vault, VaultError};

/// How long one step may take. A person waits for it, and then gets a page that says to come back.
const STEP: Duration = Duration::from_secs(5);
/// How long a step waits for a connection.
const CONNECT: Duration = Duration::from_secs(3);
/// The most connections of one copy of the program.
const CONNECTIONS: u32 = 8;
/// How long making the file or the tables may take at the start. The tables of a newer release can take a
/// while, another copy of the program may be making them or writing, and a busy disk is slow to make a new
/// file; this one answers nothing until it is done.
const SETUP: Duration = Duration::from_secs(120);

static FOR_SQLITE: Migrator = sqlx::migrate!("migrations/sqlite");
static FOR_POSTGRES: Migrator = sqlx::migrate!("migrations/postgres");

/// Why a step was not done. It never holds a value of the data, so it can stand in a log.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The database said no, or cannot be reached.
    #[error("{0}")]
    Database(String),
    /// A row does not have the form it was written in.
    #[error("a row of `{0}` cannot be read")]
    Form(&'static str),
    /// It took too long.
    #[error("no answer within {} seconds", STEP.as_secs())]
    Slow,
    /// The keys were changed meanwhile, by another copy of the program. Nothing was written.
    #[error("the keys were changed meanwhile; run it again")]
    Changed,
    /// A value cannot be sealed or opened.
    #[error(transparent)]
    Vault(#[from] VaultError),
}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        // The message of a database can quote the row it is about.
        Self::Database(match &error {
            sqlx::Error::Database(error) => {
                let code = error.code();
                format!("the database answers {}", code.as_deref().unwrap_or("no"))
            }
            sqlx::Error::PoolTimedOut => "no connection is free".into(),
            sqlx::Error::Io(error) => format!("the database is away: {}", error.kind()),
            sqlx::Error::ColumnDecode { index, .. } => format!("column {index} cannot be read"),
            _ => "the database cannot be used".into(),
        })
    }
}

impl From<sqlx::migrate::MigrateError> for StoreError {
    fn from(error: sqlx::migrate::MigrateError) -> Self {
        Self::Database(format!("the tables cannot be made: {error}"))
    }
}

/// The store of one gateway.
#[derive(Debug, Clone)]
pub struct Store(Backend);

#[derive(Debug, Clone)]
enum Backend {
    /// One file, used by one process, or by two while a node switches to a new one (decision 11). Who
    /// writes waits for the one before; readers wait for nobody.
    Sqlite(SqlitePool),
    /// A schema of its own.
    Postgres(PgPool),
}

impl Store {
    /// A process-local profile, with no identity, sessions or secrets shared between runs.
    /// Pin the single SQLite connection for the entire lifetime of this ephemeral store.
    ///
    /// # Errors
    /// The local database could not initialize its schema.
    pub async fn ephemeral() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new().in_memory(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .max_lifetime(None)
            .idle_timeout(None)
            .acquire_timeout(CONNECT)
            .connect_with(options)
            .await?;
        migrations(&FOR_SQLITE).run(&pool).await?;
        Ok(Self(Backend::Sqlite(pool)))
    }

    /// Opens the file, or makes it. Its directory belongs to the gateway's user alone (decision 15): whoever
    /// can write there could change who may come in.
    ///
    /// # Errors
    /// When the file cannot be opened, or its tables cannot be made.
    pub async fn file(path: &Path) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // A step that was answered is on the disk: else a power cut could bring back a session that was
            // ended, or a policy that was replaced.
            .synchronous(SqliteSynchronous::Full)
            .busy_timeout(CONNECT);
        // The file and its tables first, on a connection of its own, as in PostgreSQL: the limits of a step
        // do not fit there. The steps keep theirs.
        let setup = options.clone().busy_timeout(SETUP);
        match tokio::time::timeout(SETUP, make_file(&setup)).await {
            Ok(made) => made?,
            Err(_) => return Err(StoreError::Slow),
        }
        let pool = SqlitePoolOptions::new()
            .max_connections(CONNECTIONS)
            .acquire_timeout(CONNECT)
            .connect_with(options)
            .await?;
        Ok(Self(Backend::Sqlite(pool)))
    }

    /// Connects to a database, and to the schema of this gateway in it. The role owns that schema and can do
    /// nothing else.
    ///
    /// # Errors
    /// When the address is wrong, nobody answers, or the tables cannot be made.
    pub async fn postgres(address: &str, schema: &str) -> Result<Self, StoreError> {
        // It stands in a setting of the connection, where nothing quotes it.
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
        if schema.is_empty() || schema.len() > 63 || !schema.chars().all(plain) {
            return Err(StoreError::Database(
                "the name of the schema is wrong".into(),
            ));
        }
        let options = PgConnectOptions::from_str(address)
            .map_err(|_| StoreError::Database("the address of the database is wrong".into()))?
            .application_name("ever-app-gateway");
        let setup = options.clone().options([
            ("search_path", schema),
            ("statement_timeout", SETUP.as_millis().to_string().as_str()),
        ]);
        match tokio::time::timeout(SETUP, make_tables(&setup, schema)).await {
            Ok(made) => made?,
            Err(_) => return Err(StoreError::Slow),
        }
        let options = options.options([
            ("search_path", schema),
            // The step ends there too, and does not go on alone after this program gave up.
            ("statement_timeout", STEP.as_millis().to_string().as_str()),
        ]);
        let pool = PgPoolOptions::new()
            .max_connections(CONNECTIONS)
            .acquire_timeout(CONNECT)
            .connect_with(options)
            .await?;
        Ok(Self(Backend::Postgres(pool)))
    }

    /// Does one step, and writes its lines for the audit with it.
    pub async fn step(&self, op: &StoreOp, audit: &[AuditLine]) -> Answered {
        let done = async {
            match &self.0 {
                Backend::Sqlite(pool) => steps::sqlite::run(pool, op, audit).await,
                Backend::Postgres(pool) => steps::postgres::run(pool, op, audit).await,
            }
        };
        match within(done).await {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!(%error, step = name(op), "the store did not do a step");
                Answered::Away
            }
        }
    }

    /// Takes away what has ended. Says how many rows that were.
    ///
    /// # Errors
    /// When the store cannot do it.
    pub async fn sweep(&self, now: Millis) -> Result<u64, StoreError> {
        let done = async {
            match &self.0 {
                Backend::Sqlite(pool) => steps::sqlite::sweep(pool, now).await,
                Backend::Postgres(pool) => steps::postgres::sweep(pool, now).await,
            }
        };
        within(done).await
    }

    /// Seals every value with the newest key that still names an older one. Afterwards the older keys are not
    /// needed any more. Says how many values that were.
    ///
    /// # Errors
    /// When the store cannot do it, or a value is sealed with a key that is not there.
    /// [`StoreError::Changed`]: another copy changed the keys at the same moment; running it again helps.
    pub async fn seal_again(&self, vault: &Vault) -> Result<u64, StoreError> {
        let done = async {
            match &self.0 {
                Backend::Sqlite(pool) => steps::sqlite::seal_again(pool, vault).await,
                Backend::Postgres(pool) => steps::postgres::seal_again(pool, vault).await,
            }
        };
        within(done).await
    }

    /// The gateway's control key (plan section 3, L3), when it has made one.
    ///
    /// # Errors
    /// When the store cannot answer.
    pub async fn control_key(&self) -> Result<Option<ControlKey>, StoreError> {
        let done = async {
            match &self.0 {
                Backend::Sqlite(pool) => steps::sqlite::control_key(pool).await,
                Backend::Postgres(pool) => steps::postgres::control_key(pool).await,
            }
        };
        within(done).await
    }

    /// Keeps `made` as the control key unless there is one already, and answers the one that is kept: two
    /// copies of the program that start together sign with one key.
    ///
    /// # Errors
    /// When the store cannot do it.
    pub async fn keep_control_key(&self, made: &ControlKey) -> Result<ControlKey, StoreError> {
        let done = async {
            match &self.0 {
                Backend::Sqlite(pool) => steps::sqlite::keep_control_key(pool, made).await,
                Backend::Postgres(pool) => steps::postgres::keep_control_key(pool, made).await,
            }
        };
        within(done).await
    }

    /// The version of the policy document in the store; `None` without one.
    ///
    /// # Errors
    /// When the store cannot answer.
    pub async fn policy_version(&self) -> Result<Option<u64>, StoreError> {
        let done = async {
            match &self.0 {
                Backend::Sqlite(pool) => steps::sqlite::policy_version(pool).await,
                Backend::Postgres(pool) => steps::postgres::policy_version(pool).await,
            }
        };
        within(done).await
    }

    /// The next report to the control plane (S2 section 5, rule 7): its number, one above every number given
    /// before, also by another copy and before a restart, and its body, which `make` writes for that number.
    /// The store keeps it a day ([`crate::link::REPORTS_KEPT`]).
    ///
    /// # Errors
    /// When the store cannot do it.
    pub async fn report(
        &self,
        at: Millis,
        make: &(dyn Fn(u64) -> String + Sync),
    ) -> Result<(u64, String), StoreError> {
        let done = async {
            match &self.0 {
                Backend::Sqlite(pool) => steps::sqlite::report(pool, at, make).await,
                Backend::Postgres(pool) => steps::postgres::report(pool, at, make).await,
            }
        };
        within(done).await
    }

    /// Copies a file store while it serves, with the engine's own online copy (`VACUUM INTO`, decision
    /// 19): the store at one moment, which a start opens as it is. Writers go on meanwhile. A PostgreSQL
    /// store has the copies of its cluster (H14, H15).
    ///
    /// # Errors
    /// [`StoreError::Database`]: a PostgreSQL store, a file at `to` already, or no room to write it.
    pub async fn copy(&self, to: &Path) -> Result<(), StoreError> {
        let Backend::Sqlite(pool) = &self.0 else {
            return Err(StoreError::Database(
                "a PostgreSQL store has the copies of its cluster".into(),
            ));
        };
        let to = to
            .to_str()
            .ok_or_else(|| StoreError::Database("the path of the copy is no text".into()))?;
        sqlx::query("VACUUM INTO ?1").bind(to).execute(pool).await?;
        Ok(())
    }

    /// Ends every connection.
    pub async fn close(&self) {
        match &self.0 {
            Backend::Sqlite(pool) => pool.close().await,
            Backend::Postgres(pool) => pool.close().await,
        }
    }
}

/// Makes the file, in WAL, and its tables, on a connection of its own: the limit of a step does not fit
/// there. Nothing else of this program holds a connection yet.
async fn make_file(options: &SqliteConnectOptions) -> Result<(), StoreError> {
    let mut on = SqliteConnection::connect_with(options).await?;
    let made = migrations(&FOR_SQLITE).run(&mut on).await;
    on.close().await?;
    Ok(made?)
}

/// Makes the schema and its tables, on a connection of its own: the limit of a step does not fit there.
async fn make_tables(options: &PgConnectOptions, schema: &str) -> Result<(), StoreError> {
    let mut on = PgConnection::connect_with(options).await?;
    // Whoever installed the gateway may have made it, and then the role may not make any.
    let there = "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)";
    let there: bool = sqlx::query_scalar(there)
        .bind(schema)
        .fetch_one(&mut on)
        .await?;
    if !there {
        let make = format!("CREATE SCHEMA IF NOT EXISTS {schema}");
        sqlx::query(sqlx::AssertSqlSafe(make))
            .execute(&mut on)
            .await?;
    }
    // Copies of the program that start together make the tables one after the other. The lock of sqlx
    // would be one for the whole database, which other programs and other gateways share: their
    // migrations would hold up this start, and a start of this one theirs.
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(lock_of(schema))
        .execute(&mut on)
        .await?;
    let made = migrations(&FOR_POSTGRES).run(&mut on).await;
    // Ending the connection gives the lock back too.
    on.close().await?;
    Ok(made?)
}

/// The number of the lock of one schema, the same in every copy and every release.
fn lock_of(schema: &str) -> i64 {
    let name = format!("ever-app-gateway/{schema}");
    let digest = ring::digest::digest(&ring::digest::SHA256, name.as_bytes());
    let first = digest
        .as_ref()
        .get(..8)
        .and_then(|first| first.try_into().ok());
    i64::from_be_bytes(first.unwrap_or_default())
}

/// The release before this one goes on working when a newer one has added tables: that is the way back
/// (decision 18). The lock is taken here for PostgreSQL ([`make_tables`]); a file of SQLite has one process
/// (decision 15).
fn migrations(all: &Migrator) -> Migrator {
    let mut all = Migrator {
        migrations: all.migrations.clone(),
        ..Migrator::DEFAULT
    };
    all.set_ignore_missing(true);
    all.set_locking(false);
    all
}

/// Makes the file of a store, or narrows the one that is there, to its owner alone (mode 0600): it holds the
/// sealed keys of the gateway, its control key among them (plan section 3, L3). The engine gives a journal
/// file the mode of the store only when it makes one, so one left beside it by an earlier run is narrowed
/// too. Its folder is the gateway's user's alone already (decision 15).
///
/// # Errors
/// When the file or a journal beside it cannot be made or changed.
#[cfg(unix)]
pub fn private_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let private = || std::fs::Permissions::from_mode(0o600);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(private())?;
    for end in ["-wal", "-shm", "-journal"] {
        let mut beside = path.as_os_str().to_owned();
        beside.push(end);
        match std::fs::set_permissions(&beside, private()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

async fn within<T>(step: impl Future<Output = Result<T, StoreError>>) -> Result<T, StoreError> {
    let done = tokio::time::timeout(STEP, step).await;
    done.unwrap_or(Err(StoreError::Slow))
}

/// The step's name for a log, without what it is about.
const fn name(op: &StoreOp) -> &'static str {
    match op {
        StoreOp::SessionGet { .. } => "session get",
        StoreOp::SessionPut { .. } => "session put",
        StoreOp::FirstClaim { .. } => "first claim",
        StoreOp::LocalAdmin { .. } => "local administrator",
        StoreOp::RecoveryLookup { .. } => "check administrator recovery",
        StoreOp::RecoveryUse { .. } => "complete administrator recovery",
        StoreOp::RecoveryNotices => "administrator recovery notices",
        StoreOp::SessionSeen { .. } => "session seen",
        StoreOp::SessionsEnd { .. } => "sessions end",
        StoreOp::HandoffPut { .. } => "handoff put",
        StoreOp::HandoffTake { .. } => "handoff take",
        StoreOp::ProbeUse { .. } => "test call",
        StoreOp::ProbeAudit => "test audit",
        StoreOp::KeysGet => "keys get",
        StoreOp::KeysPut { .. } => "keys put",
        StoreOp::PolicyGet { .. } => "policy get",
        StoreOp::PolicyPut { .. } => "policy put",
        StoreOp::PolicyRefused { .. } => "policy refused",
        StoreOp::PolicyRefusals => "policy refusals",
    }
}
