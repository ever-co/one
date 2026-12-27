//! Spec 010 (security walkthrough §6 item 21): per-plugin database roles, proven against real
//! Postgres. Each test provisions a scratch database with a random role prefix (bootstrap as the
//! superuser, then migrate as the migrator), runs, and drops both (roles belong to the whole
//! cluster), except in CI (see [`Scratch`]'s `Drop`). Without `DATABASE_URL`, or when its role
//! cannot create roles, a test skips.

use axum::http::{Method, StatusCode};
use ever_one_db::roles::{DomainMap, RoleMode};
use serde_json::json;
use sqlx::PgPool;

use super::{App, Jobs, assemble, base_config, database_url, slots, unique};
use crate::config::Config;
use crate::db_roles::RoleScratch;

/// A provisioned scratch database, dropped with its roles when the test ends (even by panic),
/// outside CI.
struct Scratch {
    inner: Option<RoleScratch>,
    config: Config,
}

impl Scratch {
    /// A scratch database for `mode`, bootstrapped and migrated; `None` (with a message) when
    /// there is no database or no superuser to provision it.
    async fn provisioned(mode: RoleMode, domains: DomainMap) -> Option<Self> {
        let scratch = Self::unprovisioned(mode, domains).await?;
        scratch
            .inner()
            .provision(&scratch.config)
            .await
            .expect("bootstrap and migrate the scratch database");
        Some(scratch)
    }

    /// The database and its configuration, nothing provisioned yet.
    async fn unprovisioned(mode: RoleMode, domains: DomainMap) -> Option<Self> {
        let Some(admin) = database_url() else {
            eprintln!("DATABASE_URL not set; skipping");
            return None;
        };
        let pool = ever_one_db::connect(&admin, 1).await.expect("connect");
        let superuser: bool =
            sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname = current_user")
                .fetch_one(&pool)
                .await
                .unwrap_or(false);
        pool.close().await;
        if !superuser {
            eprintln!("DATABASE_URL's role cannot bootstrap roles (not a superuser); skipping");
            return None;
        }
        let scratch = RoleScratch::create(&admin, "roles")
            .await
            .expect("a scratch database");
        let config = scratch.config(
            &base_config(
                String::new(),
                crate::config::DbRolesConfig::off(),
                "http://localhost:8970",
                &serde_json::json!({}),
            ),
            mode,
            domains,
        );
        Some(Self {
            inner: Some(scratch),
            config,
        })
    }

    fn inner(&self) -> &RoleScratch {
        self.inner.as_ref().expect("dropped only at the end")
    }

    fn prefix(&self) -> &str {
        self.inner().names.prefix()
    }

    async fn app(&self) -> App {
        app_for(&self.config).await
    }

    /// A superuser pool on the scratch database.
    async fn admin(&self) -> PgPool {
        ever_one_db::connect(self.inner().admin_db.as_str(), 2)
            .await
            .expect("connect as the admin")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let Some(scratch) = self.inner.take() else {
            return;
        };
        // CI keeps the database: its Postgres goes with the job. A `DROP DATABASE` there waited 30
        // to 44 s for every backend to accept its ProcSignalBarrier, and its transaction id held
        // the whole cluster's horizon back meanwhile, past `wait_for_the_horizon`'s 30 s: four or
        // five e2e tests beside it failed.
        if std::env::var_os("CI").is_some() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current()
            && runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(|| {
                runtime.block_on(async {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(30),
                        scratch.drop_all(),
                    )
                    .await;
                });
            });
        }
    }
}

async fn app_for(config: &Config) -> App {
    // An `isolated` app can open a connection per plugin domain it uses (over a hundred exist):
    // count it as six ordinary apps, so the suite beside it stays inside Postgres's limit.
    let slot = slots(6).await;
    let assembled = assemble(config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let app = App::new(config, assembled, jobs, slot);
    app.drain_consumers().await;
    app
}

/// The SQLSTATE a statement fails with on `pool` (`None` when it succeeds).
async fn sqlstate(pool: &PgPool, sql: &str) -> Option<String> {
    match sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
    {
        Ok(_) => None,
        Err(e) => Some(
            e.as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .map_or_else(|| e.to_string(), std::borrow::Cow::into_owned),
        ),
    }
}

/// `sql` on `pool` fails for want of a privilege, not because the object is missing.
async fn refused(pool: &PgPool, sql: &str) {
    assert_eq!(
        sqlstate(pool, sql).await.as_deref(),
        Some("42501"),
        "`{sql}` must be refused for want of a privilege"
    );
}

async fn allowed(pool: &PgPool, sql: &str) {
    assert_eq!(sqlstate(pool, sql).await, None, "`{sql}` must succeed");
}

fn pool_of(app: &App, plugin: &str) -> PgPool {
    app.assembled
        .pools
        .for_plugin(plugin)
        .unwrap_or_else(|| panic!("{plugin} has its own pool in isolated"))
}

async fn current_user(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The main proof: one plugin's SQL cannot read or change another plugin's sealed data, cannot
/// take on another identity, cannot read the core's secrets, and cannot change any schema;
/// while every plugin still does its own work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_role_cannot_read_another_plugins_sealed_table() {
    let Some(scratch) = Scratch::provisioned(RoleMode::Isolated, DomainMap::default()).await else {
        return;
    };
    let app = scratch.app().await;
    let prefix = scratch.prefix().to_owned();

    // Sealed rows in two plugins' tables, through the public API.
    let mut alice = app.sign_in(&unique("alice")).await;
    let (status, team) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Sealed" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "environment": "production", "name": "API_KEY", "value": "s3cr3t" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, endpoint) = alice
        .call(
            Method::POST,
            "/v1/webhooks",
            Some(json!({ "url": "http://127.0.0.1:9/hook" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{endpoint}");

    let contact = pool_of(&app, "contact");
    refused(&contact, "SELECT * FROM p_secrets_ever.secret_values").await;
    refused(
        &contact,
        "UPDATE p_webhooks.endpoints SET url = 'https://attacker.test'",
    )
    .await;
    // No other identity is reachable: not by SET ROLE, not by set_config, not by RESET ROLE.
    refused(&contact, &format!("SET ROLE {prefix}_app_secrets_ever")).await;
    refused(
        &contact,
        &format!("SELECT set_config('role', '{prefix}_app_secrets_ever', false)"),
    )
    .await;
    {
        let mut conn = contact.acquire().await.unwrap();
        sqlx::raw_sql("RESET ROLE")
            .execute(&mut *conn)
            .await
            .unwrap();
        let after = sqlx::raw_sql("SELECT * FROM p_secrets_ever.secret_values")
            .execute(&mut *conn)
            .await
            .unwrap_err();
        assert_eq!(
            after
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref(),
            Some("42501"),
            "RESET ROLE gains nothing: {after}"
        );
    }
    // The core's secrets: sign-in links, session and key hashes.
    refused(&contact, "SELECT payload FROM one_job").await;
    refused(&contact, "SELECT token_hash FROM one_sessions").await;
    refused(&contact, "SELECT key_hash FROM one_api_keys").await;
    // No DDL, in its own schema or in public.
    refused(&contact, "CREATE TABLE p_contact.x (i int)").await;
    refused(&contact, "CREATE TABLE public.x (i int)").await;

    // Positive controls: the refusals above are privileges, not missing tables (42P01).
    let count = |pool: PgPool, sql: &'static str| async move {
        sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|e| panic!("`{sql}`: {e}"))
    };
    assert!(
        count(
            pool_of(&app, "secrets-ever"),
            "SELECT count(*) FROM p_secrets_ever.secret_values"
        )
        .await
            >= 1
    );
    assert!(
        count(
            pool_of(&app, "webhooks"),
            "SELECT count(*) FROM p_webhooks.endpoints"
        )
        .await
            >= 1
    );
    allowed(
        &pool_of(&app, "mcp"),
        "SELECT key_hash FROM one_api_keys LIMIT 1",
    )
    .await;
    // contact's own work: the active workspace, its table, the audit log, the outbox, a job.
    let lead = json!({ "first_name": "Ada", "last_name": "L", "email": "ada@example.com",
                       "company": "Acme", "message": "Enterprise please", "kubernetes": true });
    let (status, created) = alice.call(Method::POST, "/v1/contact", Some(lead)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    for (plugin, pool) in [
        ("contact", pool_of(&app, "contact")),
        ("secrets-ever", pool_of(&app, "secrets-ever")),
        ("webhooks", pool_of(&app, "webhooks")),
    ] {
        assert_eq!(
            current_user(&pool).await,
            format!("{prefix}_login_{}", plugin.replace('-', "_"))
        );
    }
    assert_eq!(
        current_user(&app.assembled.state.pool).await,
        format!("{prefix}_login_core")
    );

    // And the product still works: the secret comes back out through the API.
    let (status, exported) = alice
        .call(
            Method::POST,
            "/v1/secrets/export",
            Some(json!({ "environment": "production" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    assert_eq!(exported["API_KEY"], "s3cr3t", "{exported}");
}

/// The sweep: for every declared sealed column, every other domain's pool, and the core's, is
/// refused; the owning plugin's pool is not. Privileges are checked when a statement starts, so
/// `LIMIT 0` is enough.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_plugin_reaches_a_sealed_table_it_does_not_own() {
    let Some(scratch) = Scratch::provisioned(RoleMode::Isolated, DomainMap::default()).await else {
        return;
    };
    let app = scratch.app().await;
    let columns = crate::composition::sealed_columns();
    assert!(columns.len() >= 8, "{columns:?}");
    let domains: Vec<_> = app
        .assembled
        .pools
        .domains
        .iter()
        .filter(|d| d.taken)
        .cloned()
        .collect();
    assert!(domains.len() > 20, "one pool per plugin that took one");
    for (owner, column) in &columns {
        let sql = format!("SELECT 1 FROM {} LIMIT 0", column.table);
        for d in &domains {
            if d.plugins.iter().any(|p| p == owner) {
                allowed(&d.pool, &sql).await;
            } else {
                assert_eq!(
                    sqlstate(&d.pool, &sql).await.as_deref(),
                    Some("42501"),
                    "domain `{}` reaches {}",
                    d.name,
                    column.table
                );
            }
        }
        refused(&app.assembled.state.pool, &sql).await;
    }
}

/// In `split`, the one runtime login can do everything the product does and nothing that
/// changes the schema or rewrites history: it owns nothing, so it cannot disable or drop a
/// trigger, truncate, or drop a table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runtime_cannot_rewrite_history_or_change_the_schema() {
    let Some(scratch) = Scratch::provisioned(RoleMode::Split, DomainMap::default()).await else {
        return;
    };
    let app = scratch.app().await;
    let runtime = &app.assembled.state.pool;
    assert_eq!(
        current_user(runtime).await,
        format!("{}_login_all", scratch.prefix())
    );
    for sql in [
        "ALTER TABLE one_audit DISABLE TRIGGER one_audit_immutable",
        "DROP TRIGGER one_audit_immutable ON one_audit",
        "TRUNCATE one_audit",
        "ALTER TABLE ledger_entry DISABLE TRIGGER ALL",
        "DROP TABLE p_projects.projects",
        "CREATE TABLE public.x (i int)",
    ] {
        refused(runtime, sql).await;
    }
    // Ordinary use works.
    let mut alice = app.sign_in(&unique("alice")).await;
    let (status, team) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Split" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    // Every object belongs to its owner role, none to a login.
    let admin = scratch.admin().await;
    let owners: Vec<(String, String)> = sqlx::query_as(
        r"SELECT n.nspname || '.' || c.relname, pg_get_userbyid(c.relowner)::text
            FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
           WHERE c.relkind IN ('r', 'p', 'v', 'm')
             AND (n.nspname LIKE 'p\_%' OR (n.nspname = 'public' AND c.relname LIKE 'one\_%'))",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    assert!(owners.len() > 40, "{owners:?}");
    for (table, owner) in &owners {
        let expected = if table.starts_with("public.") {
            format!("{}_owner_core", scratch.prefix())
        } else {
            let schema = table.split('.').next().unwrap();
            format!(
                "{}_owner_{}",
                scratch.prefix(),
                schema.trim_start_matches("p_")
            )
        };
        assert_eq!(*owner, expected, "{table}");
    }
    admin.close().await;
}

/// A migration the legacy owner applies in `off` after bootstrap (an object roles do not own).
static MADE_IN_OFF: &[ever_one_plugin_api::Migration] = &[ever_one_plugin_api::Migration {
    version: 1,
    name: "made_in_off",
    sql: "CREATE TABLE IF NOT EXISTS p_hello.made_in_off (id INT)",
}];

/// Constitution X, the rollback: after bootstrap and `split`, `off` with the old login still
/// signs in, creates a team and migrates (the legacy bridge), and `revert` gives every object
/// back to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_back_to_off_keeps_working() {
    let Some(scratch) = Scratch::unprovisioned(RoleMode::Split, DomainMap::default()).await else {
        return;
    };
    let prefix = scratch.prefix().to_owned();
    // The legacy owner: an ordinary login that owns the database, as on a managed cluster.
    let legacy = format!("{prefix}_legacy");
    let password = ever_one_db::roles::derive_password(&scratch.inner().key, &legacy);
    let admin = scratch.admin().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {legacy} LOGIN PASSWORD '{password}';
         ALTER DATABASE {} OWNER TO {legacy};",
        scratch.inner().database
    )))
    .execute(&admin)
    .await
    .unwrap();
    let mut legacy_url = scratch.inner().admin_db.clone();
    legacy_url.set_username(&legacy).unwrap();
    legacy_url.set_password(Some(&password)).unwrap();
    let off = {
        let mut off = scratch.config.clone();
        off.database_url = legacy_url.to_string();
        off.db_roles = crate::config::DbRolesConfig::off();
        off
    };

    // Today: `off`, everything owned by the legacy login.
    drop(app_for(&off).await);
    scratch
        .inner()
        .provision(&scratch.config)
        .await
        .expect("bootstrap (bridging the legacy owner) and migrate in split");
    let split = scratch.app().await;
    let mut bob = split.sign_in(&unique("bob")).await;
    let (status, _) = bob
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Split" })))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    drop(split);

    // Back to `off` with the legacy URL: it migrates, signs in and creates a team.
    let app = app_for(&off).await;
    let legacy_pool = ever_one_db::connect(legacy_url.as_str(), 1).await.unwrap();
    ever_one_db::apply(
        &legacy_pool,
        &ever_one_plugin_api::MigrationSet {
            schema: "p_hello",
            migrations: MADE_IN_OFF,
        },
    )
    .await
    .expect("off still migrates");
    legacy_pool.close().await;
    let mut alice = app.sign_in(&unique("alice")).await;
    let (status, team) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": "Off again" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    drop(app);

    // `revert`: the legacy login owns every object again, exactly as before bootstrap.
    let plan = crate::db_roles::plan(&scratch.config.db_roles).unwrap();
    let mut conn = admin.acquire().await.unwrap();
    ever_one_db::roles::revert(&mut conn, &plan, &legacy, false)
        .await
        .unwrap();
    drop(conn);
    let not_legacy: Vec<(String, String)> = sqlx::query_as(
        r"SELECT n.nspname || '.' || c.relname, pg_get_userbyid(c.relowner)::text
            FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
           WHERE c.relkind IN ('r', 'p', 'v', 'm', 'S')
             AND (n.nspname LIKE 'p\_%' OR (n.nspname = 'public'
                  AND (c.relname LIKE 'one\_%' OR c.relname LIKE 'ledger\_%')))
             AND pg_get_userbyid(c.relowner) <> $1",
    )
    .bind(&legacy)
    .fetch_all(&admin)
    .await
    .unwrap();
    assert!(not_legacy.is_empty(), "{not_legacy:?}");
    let schemas: Vec<String> = sqlx::query_scalar(
        r"SELECT nspname::text FROM pg_namespace
           WHERE nspname LIKE 'p\_%' AND pg_get_userbyid(nspowner) <> $1",
    )
    .bind(&legacy)
    .fetch_all(&admin)
    .await
    .unwrap();
    assert!(schemas.is_empty(), "{schemas:?}");
    admin.close().await;
}

/// A wrong role key fails the boot naming a database login, never later on a request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_role_key_fails_the_boot_by_domain() {
    let Some(scratch) = Scratch::provisioned(RoleMode::Isolated, DomainMap::default()).await else {
        return;
    };
    let mut config = scratch.config.clone();
    config.db_roles.key = Some(ever_one_db::roles::RoleKey::from_bytes([7; 32]));
    let Err(error) = assemble(&config).await else {
        panic!("a wrong key must not boot");
    };
    let message = format!("{error:#}");
    assert!(
        message.contains(&format!("{}_login_", scratch.prefix())),
        "the error names the login: {message}"
    );
}

/// A domain map the connection budget cannot hold is refused before any plugin domain
/// connects, with the sum that broke it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_connection_budget_refuses_an_impossible_map() {
    let Some(scratch) = Scratch::provisioned(RoleMode::Isolated, DomainMap::default()).await else {
        return;
    };
    let mut config = scratch.config.clone();
    config.db_roles.connection_budget = Some(12);
    let admin = scratch.admin().await;
    let before = sessions_opened(&admin).await;
    let Err(error) = assemble(&config).await else {
        panic!("C + D·m + L is far above 12");
    };
    let message = format!("{error:#}");
    assert!(
        message.contains("ONE_DB_CONNECTION_BUDGET=12") && message.contains("C + D·m + L"),
        "{message}"
    );
    // Sessions opened, not sessions open: the check of each domain's login closes its connection,
    // so only the count of sessions shows whether it ran. A plugin's own background work may log
    // in once or twice before the refusal, and the core pool a few times; the check is one per
    // domain.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let opened = sessions_opened(&admin).await - before;
    let domains = domain_logins(&admin, scratch.prefix()).await;
    assert!(
        opened * 2 < domains,
        "{opened} sessions for {domains} plugin domains: the domains were checked before the refusal"
    );
    admin.close().await;
}

/// Sessions ever opened on `admin`'s database (`pg_stat_database.sessions`; a session's count is
/// flushed when it ends).
async fn sessions_opened(admin: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(sessions, 0) FROM pg_stat_database WHERE datname = current_database()",
    )
    .fetch_optional(admin)
    .await
    .unwrap()
    .unwrap_or(0)
}

/// The plugin domains' logins under `prefix` (every login but the core's).
async fn domain_logins(admin: &PgPool, prefix: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM pg_roles WHERE rolname LIKE $1 AND rolname <> $2")
        .bind(format!("{prefix}\\_login\\_%"))
        .bind(format!("{prefix}_login_core"))
        .fetch_one(admin)
        .await
        .unwrap()
}

/// A booted app holds no connection per plugin domain, only what its plugins use: `settle` closes
/// the connection it checks each domain's login on. Kept warm, over a hundred domains would hold as
/// many idle backends per app for the idle timeout, and CI's `e2e-roles` would run out of Postgres
/// connections with two apps at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booted_app_holds_no_connection_per_plugin_domain() {
    let Some(scratch) = Scratch::provisioned(RoleMode::Isolated, DomainMap::default()).await else {
        return;
    };
    let app = scratch.app().await;
    let admin = scratch.admin().await;
    let domains = domain_logins(&admin, scratch.prefix()).await;
    let held: Vec<String> = sqlx::query_scalar(
        "SELECT usename::text FROM pg_stat_activity
          WHERE datname = current_database() AND usename LIKE $1 AND usename <> $2
          ORDER BY 1",
    )
    .bind(format!("{}\\_login\\_%", scratch.prefix()))
    .bind(format!("{}_login_core", scratch.prefix()))
    .fetch_all(&admin)
    .await
    .unwrap();
    assert!(
        domains > 20,
        "the default map is a domain per plugin: {domains}"
    );
    assert!(
        held.len() * 4 < usize::try_from(domains).unwrap(),
        "a booted app holds {} connections for {domains} plugin domains: {held:?}",
        held.len()
    );
    drop(app);
    admin.close().await;
}
