//! `ProgramHarness` (feature `harness`): the engine on real Postgres, in a database of its own,
//! with the fake clock and crash injection (plan §4). For this crate's tests and for every crate
//! whose programs run on the engine.
//!
//! ```ignore
//! let Some(h) = ProgramHarness::new().await? else { return Ok(()) }; // no DATABASE_URL: skip
//! h.register(MyProgram)?;
//! let id = h.start::<MyProgram>(Some("res_1"), &State::default()).await?;
//! h.crash_at("apply", Point::BeforeCommit);
//! h.run_until_idle().await?;          // crashes before committing `apply`
//! let h2 = h.restart();               // a new process, after the lease
//! h2.run_until_idle().await?;         // continues at `apply`
//! ```

use std::str::FromStr as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ever_one_core::OneError;
use ever_one_db::{PgConnectOptions, PgPool};
use ever_one_test_utils::FixedClock;
use time::OffsetDateTime;
use time::macros::datetime;
use ulid::Ulid;

use crate::definition::Program;
use crate::engine::{Engine, LEASE, ProgramView};
use crate::hooks::{Crash, Faults, Hooks, Point};
use crate::model::{ProgramId, StartOptions, Status};
use crate::store::sql;

/// Where the harness's fake clock starts: Monday 2026-11-09, 00:00 UTC.
pub const EPOCH: OffsetDateTime = datetime!(2026-11-09 0:00 UTC);

/// A database created for one test and dropped with it.
pub struct TestDb {
    pool: PgPool,
    admin_url: String,
    name: String,
}

impl TestDb {
    /// Creates `one_prg_<ulid>` next to `DATABASE_URL`'s database and applies the core, audit and
    /// programs migrations. `None` when `DATABASE_URL` is not set (the test skips).
    ///
    /// # Errors
    /// When the database cannot be created or migrated.
    pub async fn create() -> Result<Option<Self>, OneError> {
        let Ok(admin_url) = std::env::var("DATABASE_URL") else {
            tracing::warn!("DATABASE_URL not set; skipping a programs test");
            return Ok(None);
        };
        let name = format!("one_prg_{}", Ulid::new().to_string().to_lowercase());
        let admin = ever_one_db::connect(&admin_url, 1).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .map_err(sql)?;
        admin.close().await;
        let options = PgConnectOptions::from_str(&admin_url)
            .map_err(|e| OneError::invalid(format!("DATABASE_URL: {e}")))?
            .database(&name);
        let pool = ever_one_db::connect_with(options, 20, None, false).await?;
        // The server's sets in the server's order (composition.rs), without ledger's: every
        // audit row reads tenancy's `one_support_grants` (spec 044 decision 25), and tenancy's
        // tables reference auth's `one_accounts`.
        for set in [
            ever_one_db::core_migration_set(),
            ever_one_audit::migration_set(),
            ever_one_auth::migration_set(),
            ever_one_tenancy::migration_set(),
            crate::migration_set(),
        ] {
            ever_one_db::apply(&pool, &set).await?;
        }
        Ok(Some(Self {
            pool,
            admin_url,
            name,
        }))
    }

    /// The test database's pool.
    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.pool
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let (url, name) = (self.admin_url.clone(), self.name.clone());
        // A runtime of its own: `Drop` cannot await, and this runs during unwinding too. The
        // test's pool is not touched (its connections live on the test's runtime, which waits
        // here); `WITH (FORCE)` ends them on the server.
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                if let Ok(admin) = ever_one_db::connect(&url, 1).await {
                    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
                    )))
                    .execute(&admin)
                    .await;
                    admin.close().await;
                }
            });
        })
        .join();
    }
}

/// One-shot crash points: the first time a program reaches `(label, point)` the hook crashes it.
#[derive(Default)]
pub struct CrashPoints {
    points: Mutex<Vec<(String, Point)>>,
    hits: Mutex<Vec<(String, Point)>>,
}

impl CrashPoints {
    /// Arms a crash at `label`, `point`.
    pub fn arm(&self, label: &str, point: Point) {
        self.points
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((label.to_owned(), point));
    }

    /// The crashes that happened, in order.
    #[must_use]
    pub fn hits(&self) -> Vec<(String, Point)> {
        self.hits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Hooks for CrashPoints {
    fn at(&self, point: Point, _program: &ProgramId, label: &str) -> Result<(), Crash> {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = points.iter().position(|(l, p)| l == label && *p == point) {
            points.remove(i);
            self.hits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((label.to_owned(), point));
            return Err(Crash);
        }
        Ok(())
    }
}

/// The engine on a database of its own, a fake clock and crash points.
pub struct ProgramHarness {
    db: Arc<TestDb>,
    clock: Arc<FixedClock>,
    crashes: Arc<CrashPoints>,
    engine: Engine,
    generation: u32,
}

impl ProgramHarness {
    /// A harness with no faults. `None` when `DATABASE_URL` is not set.
    ///
    /// # Errors
    /// When the database cannot be prepared.
    pub async fn new() -> Result<Option<Self>, OneError> {
        Self::with_faults(Faults::default()).await
    }

    /// A harness whose engine runs with `faults` (the known-good controls).
    ///
    /// # Errors
    /// When the database cannot be prepared.
    pub async fn with_faults(faults: Faults) -> Result<Option<Self>, OneError> {
        let Some(db) = TestDb::create().await? else {
            return Ok(None);
        };
        let clock = Arc::new(FixedClock::at(EPOCH));
        let crashes = Arc::new(CrashPoints::default());
        let engine = Engine::builder(db.pool().clone())
            .clock(clock.clone())
            .worker("w_harness_0")
            .hooks(crashes.clone())
            .faults(faults)
            .build();
        Ok(Some(Self {
            db: Arc::new(db),
            clock,
            crashes,
            engine,
            generation: 0,
        }))
    }

    /// The engine (worker `w_harness_<generation>`).
    #[must_use]
    pub const fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The database.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    /// The fake clock.
    #[must_use]
    pub fn clock(&self) -> &FixedClock {
        &self.clock
    }

    /// The fake clock, to hand to a program that moves time inside a step.
    #[must_use]
    pub fn shared_clock(&self) -> Arc<FixedClock> {
        self.clock.clone()
    }

    /// Moves the fake clock forward.
    pub fn advance(&self, by: Duration) {
        self.clock
            .advance(time::Duration::try_from(by).unwrap_or(time::Duration::MAX));
    }

    /// The crash points.
    #[must_use]
    pub fn crashes(&self) -> &CrashPoints {
        &self.crashes
    }

    /// Arms a one-shot crash.
    pub fn crash_at(&self, label: &str, point: Point) {
        self.crashes.arm(label, point);
    }

    /// Registers a program.
    ///
    /// # Errors
    /// As [`Engine::register`].
    pub fn register<P: Program>(&self, program: P) -> Result<(), OneError> {
        self.engine.register(program)
    }

    /// Starts a program in a transaction of its own.
    ///
    /// # Errors
    /// As [`Engine::start`].
    pub async fn start<P: Program>(
        &self,
        subject: Option<&str>,
        state: &P::State,
    ) -> Result<ProgramId, OneError> {
        self.start_with::<P>(subject, state, StartOptions::default())
            .await
            .map(|s| s.id)
    }

    /// Starts a program with options.
    ///
    /// # Errors
    /// As [`Engine::start`].
    pub async fn start_with<P: Program>(
        &self,
        subject: Option<&str>,
        state: &P::State,
        options: StartOptions,
    ) -> Result<crate::Started, OneError> {
        let mut tx = self.pool().begin().await.map_err(sql)?;
        let started = self
            .engine
            .start::<P>(&mut tx, subject, state, options)
            .await?;
        tx.commit().await.map_err(sql)?;
        Ok(started)
    }

    /// Signals a program in a transaction of its own.
    ///
    /// # Errors
    /// As [`Engine::signal`].
    pub async fn signal(&self, id: &ProgramId, name: &str) -> Result<(), OneError> {
        let mut tx = self.pool().begin().await.map_err(sql)?;
        self.engine.signal(&mut tx, id, name).await?;
        tx.commit().await.map_err(sql)
    }

    /// Drives every due program (by the fake clock) until none is due.
    ///
    /// # Errors
    /// A storage failure, or more than 10 000 drives (a program that never parks).
    pub async fn run_until_idle(&self) -> Result<usize, OneError> {
        let n = self.engine.run_due(10_000).await?;
        if n >= 10_000 {
            return Err(OneError::internal(
                "a program kept running: does it ever park?",
            ));
        }
        Ok(n)
    }

    /// A new process: another worker name, the fake clock past every lease the old one held.
    #[must_use]
    pub fn restart(&self) -> Self {
        self.advance(LEASE + Duration::from_secs(1));
        let generation = self.generation + 1;
        Self {
            db: self.db.clone(),
            clock: self.clock.clone(),
            crashes: self.crashes.clone(),
            engine: self.engine.as_worker(format!("w_harness_{generation}")),
            generation,
        }
    }

    /// Another worker on the same database, now (no lease has expired).
    #[must_use]
    pub fn worker(&self, name: &str) -> Engine {
        self.engine.as_worker(name)
    }

    /// A program's view.
    ///
    /// # Errors
    /// When it does not exist, or a storage failure.
    pub async fn get(&self, id: &ProgramId) -> Result<ProgramView, OneError> {
        self.engine
            .get(id)
            .await?
            .ok_or_else(|| OneError::not_found(format!("program {id}")))
    }

    /// A program's status.
    ///
    /// # Errors
    /// As [`ProgramHarness::get`].
    pub async fn status(&self, id: &ProgramId) -> Result<Status, OneError> {
        Ok(self.get(id).await?.status)
    }
}
