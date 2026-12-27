//! What the tests of the store and of the loop around the core share: a store of each kind, and the way to
//! its database around the store.
//!
//! Without `DATABASE_URL` the tests of PostgreSQL fail, unless `EVER_ALLOW_NO_DB` is set: a green run that
//! skipped them would say nothing about the database of every cluster.
#![allow(dead_code, reason = "each file of tests uses a part of this")]

use std::path::PathBuf;
use std::str::FromStr as _;
use std::time::Duration;

use ever_one_app_gateway_server::store::Store;
use sqlx::Connection as _;

/// Where the store of one test lies.
pub(crate) enum At {
    File(PathBuf),
    Schema { address: String, schema: String },
}

/// The store of one test, and the way to its database around the store.
pub(crate) struct Db {
    pub(crate) store: Store,
    pub(crate) at: At,
}

pub(crate) fn fresh() -> String {
    ulid::Ulid::new().to_string().to_lowercase()
}

impl Db {
    pub(crate) async fn sqlite() -> Self {
        let folder = std::env::temp_dir().join(format!("ever-gateway-store-{}", fresh()));
        std::fs::create_dir_all(&folder).expect("a folder for the file");
        let path = folder.join("gateway.db");
        let store = Store::file(&path).await.expect("the file opens");
        Self {
            store,
            at: At::File(path),
        }
    }

    pub(crate) async fn postgres() -> Option<Self> {
        let Ok(address) = std::env::var("DATABASE_URL") else {
            assert!(
                std::env::var("EVER_ALLOW_NO_DB").is_ok(),
                "DATABASE_URL is not set, and EVER_ALLOW_NO_DB is not either: the store of every cluster would go \
                 untested"
            );
            eprintln!("SKIPPED: DATABASE_URL is not set");
            return None;
        };
        let schema = format!("gtw_{}", fresh());
        let store = Store::postgres(&address, &schema).await;
        let store = store.expect("DATABASE_URL is set, and the store opens there");
        Some(Self {
            store,
            at: At::Schema { address, schema },
        })
    }

    pub(crate) const fn postgres_here(&self) -> bool {
        matches!(self.at, At::Schema { .. })
    }

    /// The program starts again on the same data.
    pub(crate) async fn again(&self) -> Store {
        match &self.at {
            At::File(path) => Store::file(path).await.expect("the file opens again"),
            At::Schema { address, schema } => {
                let store = Store::postgres(address, schema).await;
                store.expect("the schema opens again")
            }
        }
    }

    /// Runs one statement around the store, in the schema of this test.
    pub(crate) async fn sql(&self, statement: &str) {
        let statement = sqlx::AssertSqlSafe(statement.to_owned());
        match &self.at {
            At::File(path) => {
                let mut on = sqlite_connection(path).await;
                sqlx::query(statement).execute(&mut on).await.expect(SQL);
            }
            At::Schema { address, schema } => {
                let mut on = postgres_connection(address, schema).await;
                sqlx::query(statement).execute(&mut on).await.expect(SQL);
            }
        }
    }

    pub(crate) async fn count(&self, table: &str) -> i64 {
        let statement = sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}"));
        match &self.at {
            At::File(path) => {
                let mut on = sqlite_connection(path).await;
                sqlx::query_scalar(statement)
                    .fetch_one(&mut on)
                    .await
                    .expect(SQL)
            }
            At::Schema { address, schema } => {
                let mut on = postgres_connection(address, schema).await;
                sqlx::query_scalar(statement)
                    .fetch_one(&mut on)
                    .await
                    .expect(SQL)
            }
        }
    }

    /// Takes away what the test made. A test that failed leaves it, to be looked at.
    pub(crate) async fn done(self) {
        self.store.close().await;
        match &self.at {
            At::File(path) => {
                if let Some(folder) = path.parent() {
                    // The file can be held a moment longer on Windows; a folder in the temp folder may stay.
                    let _ = std::fs::remove_dir_all(folder);
                }
            }
            At::Schema { address, schema } => {
                let mut on = postgres_connection(address, schema).await;
                let drop = sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE"));
                sqlx::query(drop).execute(&mut on).await.expect(SQL);
            }
        }
    }
}

pub(crate) const SQL: &str = "the statement of the test";

/// A connection around the store that holds the lock of a writer, or of a table.
pub(crate) enum Held {
    Sqlite(sqlx::SqliteConnection),
    Postgres(sqlx::PgConnection),
}

impl Db {
    pub(crate) async fn hold(&self) -> Held {
        match &self.at {
            At::File(path) => {
                let mut on = sqlite_connection(path).await;
                sqlx::query("BEGIN IMMEDIATE")
                    .execute(&mut on)
                    .await
                    .expect(SQL);
                Held::Sqlite(on)
            }
            At::Schema { address, schema } => {
                let mut on = postgres_connection(address, schema).await;
                sqlx::query("BEGIN").execute(&mut on).await.expect(SQL);
                let lock = "LOCK TABLE gtw_sessions, gtw_keys IN ACCESS EXCLUSIVE MODE";
                sqlx::query(lock).execute(&mut on).await.expect(SQL);
                Held::Postgres(on)
            }
        }
    }

    /// Everything the database holds for this gateway, as the bytes of its files or the text of its rows.
    pub(crate) async fn everything(&self) -> Vec<u8> {
        match &self.at {
            At::File(path) => {
                let mut all = Vec::new();
                for end in ["", "-wal", "-shm", "-journal"] {
                    let mut name = path.clone().into_os_string();
                    name.push(end);
                    all.extend(std::fs::read(name).unwrap_or_default());
                }
                all
            }
            At::Schema { address, schema } => {
                let mut on = postgres_connection(address, schema).await;
                let tables = "SELECT table_name::text FROM information_schema.tables WHERE table_schema = $1";
                let tables: Vec<String> = sqlx::query_scalar(tables)
                    .bind(schema)
                    .fetch_all(&mut on)
                    .await
                    .expect(SQL);
                assert!(tables.len() > 5, "{tables:?}");
                let mut all = Vec::new();
                for table in tables {
                    let rows =
                        format!("SELECT coalesce(string_agg(t::text, E'\\n'), '') FROM {table} t");
                    let rows: String = sqlx::query_scalar(sqlx::AssertSqlSafe(rows))
                        .fetch_one(&mut on)
                        .await
                        .expect(SQL);
                    all.extend(rows.into_bytes());
                }
                all
            }
        }
    }
}

impl Held {
    pub(crate) async fn release(self) {
        match self {
            Self::Sqlite(mut on) => {
                sqlx::query("ROLLBACK").execute(&mut on).await.expect(SQL);
            }
            Self::Postgres(mut on) => {
                sqlx::query("ROLLBACK").execute(&mut on).await.expect(SQL);
            }
        }
    }
}

pub(crate) async fn sqlite_connection(path: &std::path::Path) -> sqlx::SqliteConnection {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .busy_timeout(Duration::from_secs(10));
    sqlx::SqliteConnection::connect_with(&options)
        .await
        .expect("the file")
}

pub(crate) async fn postgres_connection(address: &str, schema: &str) -> sqlx::PgConnection {
    let options = sqlx::postgres::PgConnectOptions::from_str(address).expect("DATABASE_URL");
    let options = options.options([("search_path", schema)]);
    sqlx::PgConnection::connect_with(&options)
        .await
        .expect("the database")
}

/// Each test runs once on each database.
macro_rules! both {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite() {
                super::$name(super::Db::sqlite().await).await;
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres() {
                if let Some(db) = super::Db::postgres().await {
                    super::$name(db).await;
                }
            }
        }
    )*};
}
