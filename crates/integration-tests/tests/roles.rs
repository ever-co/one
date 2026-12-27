//! Per-plugin database roles (spec 010) against real Postgres: migrating as each schema's owner,
//! a migration that reaches outside its schema, idempotent provisioning, and `off` creating
//! nothing. Each test makes a scratch database and a random role prefix and drops both. Skips
//! (with a message) without `DATABASE_URL`, or when its role is not a superuser.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions in tests are the point; a skip message is for the human running them"
)]

use ever_one_db::roles::{
    self, DomainMap, PluginRoles, ReconcileOptions, RoleKey, RoleNames, RolePlan,
};
use ever_one_db::{PgConnectOptions, PgPool};
use ever_one_plugin_api::{Migration, MigrationSet};

/// A scratch database and role prefix, dropped (with every role under the prefix) at the end.
struct Scratch {
    admin: String,
    database: String,
    url: url::Url,
    names: RoleNames,
    key: RoleKey,
}

impl Scratch {
    async fn new() -> Option<Self> {
        let Ok(admin) = std::env::var("DATABASE_URL") else {
            eprintln!("DATABASE_URL not set; skipping (run `just db`)");
            return None;
        };
        let pool = ever_one_db::connect(&admin, 1).await.expect("connect");
        let superuser: bool =
            sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname = current_user")
                .fetch_one(&pool)
                .await
                .unwrap();
        if !superuser {
            eprintln!("DATABASE_URL's role is not a superuser; skipping the role tests");
            pool.close().await;
            return None;
        }
        let id = ulid::Ulid::new().to_string().to_lowercase();
        let prefix = format!("i{}", &id[id.len() - 10..]);
        let database = format!("one_it_{prefix}");
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let mut url = url::Url::parse(&admin).unwrap();
        url.set_path(&format!("/{database}"));
        Some(Self {
            admin,
            database,
            url,
            names: RoleNames::new(&prefix).unwrap(),
            key: RoleKey::from_bytes([42; 32]),
        })
    }

    /// The scratch database as the superuser.
    async fn admin_pool(&self) -> PgPool {
        ever_one_db::connect(self.url.as_str(), 2).await.unwrap()
    }

    /// The scratch database as a login role, with its derived password.
    async fn login(&self, role: &str) -> PgPool {
        let options: PgConnectOptions = self.url.as_str().parse().unwrap();
        let options = options
            .username(role)
            .password(&roles::derive_password(&self.key, role));
        ever_one_db::connect_with(options, 2, None, false)
            .await
            .unwrap_or_else(|e| panic!("log in as {role}: {e}"))
    }

    async fn drop_all(&self) {
        let pool = ever_one_db::connect(&self.admin, 1).await.unwrap();
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.database
        )))
        .execute(&pool)
        .await;
        let names: Vec<String> =
            sqlx::query_scalar("SELECT rolname::text FROM pg_roles WHERE rolname LIKE $1")
                .bind(format!("{}\\_%", self.names.prefix()))
                .fetch_all(&pool)
                .await
                .unwrap();
        if !names.is_empty() {
            let list: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
            let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP ROLE IF EXISTS {}",
                list.join(", ")
            )))
            .execute(&pool)
            .await;
        }
        pool.close().await;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current()
            && runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(|| runtime.block_on(self.drop_all()));
        }
    }
}

const WEBHOOKS: &[Migration] = &[Migration {
    version: 1,
    name: "endpoints",
    sql: "CREATE TABLE p_webhooks.endpoints (
              id TEXT PRIMARY KEY,
              account_id TEXT NOT NULL REFERENCES one_accounts(id),
              url TEXT NOT NULL,
              n BIGSERIAL
          );
          CREATE INDEX endpoints_account ON p_webhooks.endpoints (account_id);",
}];

const ROLECHECK: &[Migration] = &[Migration {
    version: 1,
    name: "own",
    sql: "CREATE TABLE p_rolecheck.own (id INT)",
}];

fn core_sets() -> Vec<MigrationSet> {
    vec![
        ever_one_db::core_migration_set(),
        ever_one_audit::migration_set(),
        ever_one_auth::migration_set(),
        ever_one_tenancy::migration_set(),
        ever_one_ledger::migration_set(),
    ]
}

fn sets() -> Vec<MigrationSet> {
    let mut sets = core_sets();
    sets.push(MigrationSet {
        schema: "p_webhooks",
        migrations: WEBHOOKS,
    });
    sets.push(MigrationSet {
        schema: "p_rolecheck",
        migrations: ROLECHECK,
    });
    sets
}

fn plan(scratch: &Scratch) -> RolePlan {
    RolePlan::build(
        scratch.names.clone(),
        &[
            PluginRoles {
                id: "webhooks",
                schema: Some("p_webhooks"),
                core_access: &[],
            },
            PluginRoles {
                id: "rolecheck",
                schema: Some("p_rolecheck"),
                core_access: &[],
            },
        ],
        &DomainMap::default(),
    )
    .unwrap()
}

fn options(scratch: &Scratch) -> ReconcileOptions<'_> {
    ReconcileOptions {
        dry_run: false,
        rotate_passwords: false,
        key: Some(&scratch.key),
    }
}

/// Bootstraps as the superuser, then migrates as the migrator.
async fn provision(scratch: &Scratch, plan: &RolePlan) -> PgPool {
    let admin = scratch.admin_pool().await;
    let mut conn = admin.acquire().await.unwrap();
    roles::bootstrap(&mut conn, plan, &scratch.key, None, false)
        .await
        .expect("bootstrap");
    drop(conn);
    admin.close().await;
    let migrator = scratch.login(&scratch.names.migrator()).await;
    roles::migrate(&migrator, plan, &sets(), &options(scratch))
        .await
        .expect("migrate as the migrator");
    migrator
}

async fn checksums(pool: &PgPool) -> Vec<(String, i64, String)> {
    sqlx::query_as(
        "SELECT schema_name, version, checksum FROM one_migrations
          WHERE schema_name NOT LIKE 'roles:%' ORDER BY 1, 2",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migrations_run_as_their_schema_owner() {
    let Some(scratch) = Scratch::new().await else {
        return;
    };
    // Today's database first: everything applied in `off`, as the superuser.
    let admin = scratch.admin_pool().await;
    for set in sets() {
        ever_one_db::apply(&admin, &set).await.unwrap();
    }
    let before = checksums(&admin).await;

    let plan = plan(&scratch);
    let migrator = provision(&scratch, &plan).await;
    let owners: Vec<(String, String, String)> = sqlx::query_as(
        r"SELECT n.nspname::text, c.relname::text, pg_get_userbyid(c.relowner)::text
            FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
           WHERE c.relkind IN ('r', 'p', 'v', 'm', 'S', 'i')
             AND (n.nspname LIKE 'p\_%'
                  OR (n.nspname = 'public'
                      AND (c.relname LIKE 'one\_%' OR c.relname LIKE 'ledger\_%')))",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    assert!(
        owners.iter().any(|(s, ..)| s == "p_rolecheck"),
        "{owners:?}"
    );
    for (schema, table, owner) in &owners {
        let expected = if schema == "public" {
            scratch.names.owner_core()
        } else {
            scratch.names.owner(schema.trim_start_matches("p_"))
        };
        assert_eq!(*owner, expected, "{schema}.{table}");
    }
    let functions: Vec<(String, String)> = sqlx::query_as(
        r"SELECT p.proname::text, pg_get_userbyid(p.proowner)::text
            FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
           WHERE n.nspname = 'public' AND (p.proname LIKE 'one\_%' OR p.proname LIKE 'ledger\_%')",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    assert!(functions.len() >= 5, "{functions:?}");
    assert!(
        functions
            .iter()
            .all(|(_, owner)| *owner == scratch.names.owner_core()),
        "{functions:?}"
    );
    assert_eq!(checksums(&admin).await, before, "no checksum changed");
    migrator.close().await;
    admin.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_migration_cannot_reach_outside_its_schema() {
    let Some(scratch) = Scratch::new().await else {
        return;
    };
    let plan = plan(&scratch);
    let migrator = provision(&scratch, &plan).await;
    let owner = scratch.names.owner("rolecheck");
    for (version, sql) in [
        (2, "CREATE TABLE p_webhooks.evil (i INT)"),
        (3, "ALTER TABLE one_audit DISABLE TRIGGER ALL"),
        (4, "DROP TABLE p_webhooks.endpoints"),
        (5, "CREATE TABLE public.one_evil (i INT)"),
    ] {
        let migrations: &'static [Migration] = Box::leak(Box::new([Migration {
            version,
            name: "evil",
            sql,
        }]));
        let error = ever_one_db::apply_as(
            &migrator,
            &MigrationSet {
                schema: "p_rolecheck",
                migrations,
            },
            Some(&owner),
        )
        .await
        .expect_err(sql);
        assert!(error.to_string().contains("42501"), "{sql}: {error}");
        let recorded: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM one_migrations WHERE schema_name = 'p_rolecheck' AND version = $1",
        )
        .bind(version)
        .fetch_one(&migrator)
        .await
        .unwrap();
        assert_eq!(recorded, 0, "{sql} was recorded");
    }
    migrator.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn role_provisioning_is_idempotent() {
    let Some(scratch) = Scratch::new().await else {
        return;
    };
    let plan = plan(&scratch);
    let admin = scratch.admin_pool().await;
    let under_prefix = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_roles WHERE rolname LIKE $1")
            .bind(format!("{}\\_%", scratch.names.prefix()))
            .fetch_one(&admin)
            .await
            .unwrap()
    };
    // A dry run on a fresh database says what it would do, and does none of it.
    let mut conn = admin.acquire().await.unwrap();
    let dry = roles::reconcile(
        &mut conn,
        &plan,
        &ReconcileOptions {
            dry_run: true,
            ..options(&scratch)
        },
    )
    .await
    .unwrap();
    drop(conn);
    assert!(
        dry.statements.iter().any(|s| s.starts_with("CREATE ROLE")),
        "{dry:?}"
    );
    assert!(
        dry.statements.iter().all(|s| !s.contains("SCRAM-SHA-256")),
        "passwords never reach a report"
    );
    assert_eq!(under_prefix().await, 0, "a dry run creates nothing");

    let migrator = provision(&scratch, &plan).await;
    assert!(under_prefix().await > 5);
    let mut conn = migrator.acquire().await.unwrap();
    let again = roles::reconcile(&mut conn, &plan, &options(&scratch))
        .await
        .unwrap();
    assert!(again.statements.is_empty(), "{:?}", again.statements);
    let migrated = roles::migrate(&migrator, &plan, &sets(), &options(&scratch))
        .await
        .unwrap();
    assert!(migrated.roles.statements.is_empty(), "{:?}", migrated.roles);
    assert!(migrated.applied.iter().all(|a| a.applied.is_empty()));
    // The runtime's check: every migration applied, and the roles are this plan's.
    let core = scratch.login(&scratch.names.login_core()).await;
    assert!(
        ever_one_db::pending(&core, &sets())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(roles::plan_is_current(&core, &plan).await.unwrap());
    let other = RolePlan::build(
        scratch.names.clone(),
        &[PluginRoles {
            id: "webhooks",
            schema: Some("p_webhooks"),
            core_access: &[ever_one_plugin_api::CoreAccess::Directory],
        }],
        &DomainMap::default(),
    )
    .unwrap();
    assert!(
        !roles::plan_is_current(&core, &other).await.unwrap(),
        "another build's grants are not current"
    );
    drop(conn);
    core.close().await;
    migrator.close().await;
    admin.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn off_mode_creates_no_roles() {
    let Some(scratch) = Scratch::new().await else {
        return;
    };
    let admin = scratch.admin_pool().await;
    for set in sets() {
        ever_one_db::apply(&admin, &set).await.unwrap();
    }
    let under_prefix: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_roles WHERE rolname LIKE $1")
            .bind(format!("{}\\_%", scratch.names.prefix()))
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(under_prefix, 0);
    // Nothing is owned by, or granted to, any role but the one that migrated.
    let others: Vec<String> = sqlx::query_scalar(
        r"SELECT DISTINCT pg_get_userbyid(c.relowner)::text
            FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
           WHERE n.nspname LIKE 'p\_%' OR (n.nspname = 'public' AND c.relname LIKE 'one\_%')
          UNION
          SELECT DISTINCT pg_get_userbyid(a.grantee)::text
            FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            CROSS JOIN LATERAL aclexplode(c.relacl) a
           WHERE n.nspname LIKE 'p\_%' OR (n.nspname = 'public' AND c.relname LIKE 'one\_%')",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    let me: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&admin)
        .await
        .unwrap();
    assert_eq!(others, [me]);
    admin.close().await;
}
