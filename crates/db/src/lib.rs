//! `ever-one-db` — Postgres access, migrations, the outbox and the job queue.
//!
//! This tier owns *how* things are stored; the foundation owns *what* they are and knows nothing
//! about this crate. Everything here is tested against **real Postgres** — advisory locks,
//! `SKIP LOCKED` and transactional DDL are all load-bearing and a SQLite stand-in would hide them.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod error;
pub mod migrate;
pub mod outbox;
pub mod outbox_source;
pub mod roles;

pub use error::{DbError, DbResult};
pub use migrate::{AppliedReport, apply, apply_as, pending};
pub use outbox::{
    BACKOFF_BASE_SECONDS, BACKOFF_CAP_SECONDS, CLAIM_JOB, CORE_MIGRATIONS, ClaimedJob,
    ConsumerCursor, OutboxRow, OutboxWriter, backoff_seconds, claim_job, complete_job,
    complete_job_keeping, consumer_lags, consumer_offset, consumer_start, core_migration_set,
    cursor_ahead, enqueue_job, enqueue_job_once, park_job, parked_job_count, read_after,
    release_job_with_backoff, set_consumer_offset,
};
pub use outbox_source::PgOutboxSource;
pub use sqlx::postgres::PgConnectOptions;
pub use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use sqlx::postgres::PgPoolOptions;

/// A LISTEN connection of its own: opened as `pool`'s role at `pool`'s address, but outside
/// `pool`, so every pooled connection stays for queries. A `sqlx` listener taken from a pool holds
/// its connection for its whole life: a pool of three would serve queries on two. A domain pool
/// may hold a single connection (`ONE_DB_PLUGIN_MAX_CONNECTIONS=1`), which such a listener would
/// starve. Spec 010 §2.3 counts these connections in the budget (L). Opening it waits as long as
/// the pools do (10 s), not sqlx's 30 s: the program engine's loop waits for it.
///
/// # Errors
/// When the connection cannot be opened.
pub async fn listener(pool: &PgPool) -> Result<sqlx::postgres::PgListener, sqlx::Error> {
    let own = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .max_lifetime(None)
        .idle_timeout(None)
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let mut listener = sqlx::postgres::PgListener::connect_with(&own).await?;
    listener.ignore_pool_close_event(true);
    Ok(listener)
}

/// Opens a pool from connection options (a role's login, an `application_name`). With `idle`,
/// connections idle that long are closed and none is kept open: behind a session pooler every
/// open client connection holds a server slot. `lazy` connects on first use.
///
/// # Errors
/// [`DbError::Sql`] (with the SQLSTATE) if an eager pool cannot connect.
pub async fn connect_with(
    options: PgConnectOptions,
    max_connections: u32,
    idle: Option<std::time::Duration>,
    lazy: bool,
) -> DbResult<PgPool> {
    let mut pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(std::time::Duration::from_secs(10));
    if let Some(idle) = idle {
        pool = pool.min_connections(0).idle_timeout(idle);
    }
    if lazy {
        Ok(pool.connect_lazy_with(options))
    } else {
        pool.connect_with(options)
            .await
            .map_err(|e| DbError::from_sqlx(&e))
    }
}

/// Opens a connection pool.
///
/// # Errors
/// [`DbError::Sql`] if the pool cannot be established.
pub async fn connect(url: &str, max_connections: u32) -> DbResult<PgPool> {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(url)
        .await
        .map_err(DbError::sql)
}

/// Opens a pool without connecting yet, so a server can start and report "not ready" instead of
/// crashing while the database comes up.
///
/// # Errors
/// [`DbError::Sql`] if the URL is malformed.
pub fn connect_lazy(url: &str, max_connections: u32) -> DbResult<PgPool> {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_lazy(url)
        .map_err(DbError::sql)
}

impl From<DbError> for ever_one_core::OneError {
    fn from(error: DbError) -> Self {
        Self::Upstream {
            service: "postgres".to_owned(),
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    /// A listener of its own takes none of its pool's connections: a pool of one still serves a
    /// query while it listens (CI's role job runs every domain with one connection). Known-good
    /// control: a listener taken from the pool itself starves a pool of one, and a pool of two
    /// hid that. Skipped without `DATABASE_URL`.
    #[tokio::test]
    async fn a_listener_of_its_own_leaves_its_pool_whole() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let pool_of = |size: u32| {
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(size)
                .acquire_timeout(Duration::from_mins(1))
                .connect_lazy(&url)
                .unwrap()
        };
        // Starved: no connection within a few seconds (a new one can take a second or two).
        let starved = |pool: sqlx::PgPool| async move {
            tokio::time::timeout(Duration::from_secs(5), pool.acquire())
                .await
                .is_err()
        };
        let one = pool_of(1);
        let mut own = super::listener(&one).await.unwrap();
        own.listen("one_test_listener").await.unwrap();
        one.acquire()
            .await
            .expect("the pool keeps its one connection");
        drop(own);

        let mut taken = sqlx::postgres::PgListener::connect_with(&one)
            .await
            .unwrap();
        taken.listen("one_test_listener").await.unwrap();
        assert!(
            starved(one.clone()).await,
            "a listener taken from a pool of one starves it"
        );
        drop(taken);
        let two = pool_of(2);
        let mut taken = sqlx::postgres::PgListener::connect_with(&two)
            .await
            .unwrap();
        taken.listen("one_test_listener").await.unwrap();
        two.acquire().await.expect("a pool of two hid it");
    }
}
