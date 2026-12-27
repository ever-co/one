//! Per-plugin database roles at run time (spec 010; security walkthrough §6 item 21): the plan
//! for this build, the pools the process connects through, migrating as the migrator, and the
//! `ever-one db-roles` subcommand.
//!
//! - `off` (the default): one pool from `DATABASE_URL`, migrations at boot, exactly as before.
//! - `split`: one pool as `<prefix>_login_all`, which inherits every app role and owns nothing.
//! - `isolated`: the core's pool as `<prefix>_login_core`, and one lazy pool per plugin domain
//!   (`application_name = ever-one/<domain>`), handed to each plugin as its own `PgPool`. The
//!   shared resources hold no pool at all, so a plugin never falls back to someone else's.
//!
//! In the role modes the runtime migrates only with `ONE_DB_MIGRATE_URL` (the migrator, a
//! development convenience); otherwise it checks that migrations and the role plan are current
//! and refuses to start until `ever-one migrate` has run.

use std::io::Write as _;
use std::time::Duration;

use anyhow::Context as _;
use clap::Subcommand;
use ever_one_db::roles::{
    self, DomainMap, PluginRoles, ReconcileOptions, RoleKey, RoleMode, RoleNames, RolePlan,
};
use ever_one_db::{PgConnectOptions, PgPool};
use ever_one_plugin_host::PluginHost;
use serde_json::json;

use crate::config::{Config, DbRolesConfig};

/// The role plan for this build's plugins and this configuration.
pub(crate) fn plan(config: &DbRolesConfig) -> anyhow::Result<RolePlan> {
    let assembled = crate::composition::plugins();
    let plugins: Vec<PluginRoles<'static>> = assembled
        .iter()
        .map(|a| PluginRoles {
            id: a.plugin.manifest().id.as_str(),
            schema: a.plugin.migrations().map(|m| m.schema),
            core_access: a.plugin.core_access(),
        })
        .collect();
    Ok(RolePlan::build(config.names()?, &plugins, &config.domains)?)
}

/// Connection options for `user` at `url`'s address (host, port, database, TLS): the URL's own
/// password when it names that user and has one, otherwise the one derived from the key.
fn login_options(
    url: &str,
    user: &str,
    key: &RoleKey,
    application: &str,
) -> anyhow::Result<PgConnectOptions> {
    let parsed = url::Url::parse(url).context("the database URL is not a URL")?;
    let keep_password = parsed.username() == user && parsed.password().is_some();
    let mut options: PgConnectOptions = url.parse().context("the database URL")?;
    options = options.username(user).application_name(application);
    if !keep_password {
        options = options.password(&roles::derive_password(key, user));
    }
    Ok(options)
}

/// Options for a URL whose user is whoever it names, or `default_user` when it names none.
fn url_options(
    url: &str,
    default_user: &str,
    key: &RoleKey,
    application: &str,
) -> anyhow::Result<PgConnectOptions> {
    let user = crate::config::url_user(url).unwrap_or_else(|| default_user.to_owned());
    login_options(url, &user, key, application)
}

/// One plugin domain's pool.
#[derive(Clone)]
pub(crate) struct DomainPool {
    pub(crate) name: String,
    pub(crate) login: String,
    pub(crate) plugins: Vec<String>,
    pub(crate) pool: PgPool,
    /// Whether a plugin of the domain took the pool at `init` (only those can connect at run
    /// time; the others stay lazy and never do, unless `reseal` needs them).
    pub(crate) taken: bool,
}

/// The pools one process connects through.
#[derive(Clone)]
pub(crate) struct Pools {
    pub(crate) mode: RoleMode,
    /// The core runtime's pool (every pool in `off` and `split`).
    pub(crate) core: PgPool,
    /// `isolated`: one per plugin domain (after [`Pools::settle`], only those a plugin took).
    pub(crate) domains: Vec<DomainPool>,
}

impl Pools {
    /// Connects the core pool and, in `isolated`, creates every domain's pool without
    /// connecting it.
    pub(crate) async fn open(config: &Config, plan: Option<&RolePlan>) -> anyhow::Result<Self> {
        let roles = &config.db_roles;
        let (mode @ (RoleMode::Split | RoleMode::Isolated), Some(plan)) = (roles.mode, plan) else {
            let core = ever_one_db::connect(&config.database_url, config.db_max_connections)
                .await
                .context("connect to Postgres (is `just db` running?)")?;
            return Ok(Self {
                mode: RoleMode::Off,
                core,
                domains: Vec::new(),
            });
        };
        let key = roles.key()?;
        let login = plan
            .core_login(mode)
            .context("a role mode has a core login")?;
        let options = login_options(&config.database_url, &login, key, "ever-one/core")?;
        let core = ever_one_db::connect_with(options, config.db_max_connections, None, false)
            .await
            .with_context(|| {
                format!(
                    "connect to Postgres as `{login}` (domain `core`): is ONE_DB_ROLE_KEY the \
                     one the roles were set up with, and has `ever-one db-roles bootstrap` run?"
                )
            })?;
        let mut domains = Vec::new();
        if mode == RoleMode::Isolated {
            let address = roles.plugin_url.as_deref().unwrap_or(&config.database_url);
            let idle = Duration::from_secs(roles.plugin_idle_seconds);
            for d in &plan.domains {
                let options =
                    login_options(address, &d.login, key, &format!("ever-one/{}", d.name))?;
                let pool = ever_one_db::connect_with(
                    options,
                    roles.plugin_max_connections,
                    Some(idle),
                    true,
                )
                .await?;
                domains.push(DomainPool {
                    name: d.name.clone(),
                    login: d.login.clone(),
                    plugins: d.plugins.clone(),
                    pool,
                    taken: false,
                });
            }
        }
        Ok(Self {
            mode,
            core,
            domains,
        })
    }

    /// The pool a plugin gets in place of the shared one (`isolated` only).
    pub(crate) fn for_plugin(&self, plugin: &str) -> Option<PgPool> {
        self.domains
            .iter()
            .find(|d| d.plugins.iter().any(|p| p == plugin))
            .map(|d| d.pool.clone())
    }

    /// The pool a plugin's SQL runs on: its domain's, or the core's in `off` and `split`.
    pub(crate) fn of_plugin(&self, plugin: &str) -> PgPool {
        self.for_plugin(plugin).unwrap_or_else(|| self.core.clone())
    }

    /// After the plugins started: marks the domain pools a plugin took, refuses to go on when one
    /// of them is smaller than what one call holds there at once ([`held_at_once_shortfall`]) or
    /// when they could open more connections than `ONE_DB_CONNECTION_BUDGET`, then connects each of
    /// them once, one at a time, and closes that connection again, so a wrong key or a missing
    /// role fails the boot naming the domain's login rather than a request later. Every domain
    /// pool then stays empty until its plugin asks (a dormant plugin never does).
    pub(crate) async fn settle(
        &mut self,
        config: &Config,
        host: &PluginHost,
    ) -> anyhow::Result<()> {
        let taken = |plugin: &str| {
            host.plugins()
                .map(|p| p.manifest().id)
                .find(|id| id.as_str() == plugin)
                .is_some_and(|id| host.resources_for(id).taken::<PgPool>())
        };
        for d in &mut self.domains {
            d.taken = d.plugins.iter().any(|p| taken(p));
        }
        let roles = &config.db_roles;
        for d in self.domains.iter().filter(|d| d.taken) {
            let running: Vec<&str> = d
                .plugins
                .iter()
                .map(String::as_str)
                .filter(|p| taken(p))
                .collect();
            if let Some(why) =
                held_at_once_shortfall(&d.name, &running, roles.plugin_max_connections)
            {
                anyhow::bail!(why);
            }
        }
        let held = self.domains.iter().filter(|d| d.taken).count();
        let listens = 1 + OWN_LISTENERS.iter().filter(|p| taken(p)).count();
        let sum = connection_sum(
            config.db_max_connections,
            held,
            roles.plugin_max_connections,
            listens,
        );
        if let Some(budget) = roles.connection_budget
            && sum > u64::from(budget)
        {
            anyhow::bail!(
                "ONE_DB_CONNECTION_BUDGET={budget}, but this process could open C + D·m + L = \
                 {} + {}·{} + {} = {sum} connections (core pool, {} plugin domains, LISTEN): \
                 group plugins with ONE_DB_DOMAINS, lower ONE_DB_PLUGIN_MAX_CONNECTIONS or \
                 ONE_DB_MAX_CONNECTIONS, or raise the budget",
                config.db_max_connections,
                held,
                roles.plugin_max_connections,
                listens,
                held
            );
        }
        for d in self.domains.iter().filter(|d| d.taken) {
            let context = || {
                format!(
                    "domain `{}`: connect as `{}` (is ONE_DB_ROLE_KEY right, and has \
                     `ever-one migrate` run with this ONE_DB_DOMAINS?)",
                    d.name, d.login
                )
            };
            let mut conn = d.pool.acquire().await.with_context(context)?;
            let user: String = sqlx::query_scalar("SELECT current_user::text")
                .fetch_one(&mut *conn)
                .await
                .with_context(context)?;
            // Closed, not handed back warm: a process at rest holds no connection per plugin
            // domain, only what its plugins use. Kept warm for the idle timeout, every boot held
            // one per domain (over a hundred), and two e2e apps at once filled Postgres. A close
            // that fails only means the server drops the session itself.
            let _ = conn.close().await;
            anyhow::ensure!(
                user == d.login,
                "domain `{}` connected as `{user}`, not `{}`",
                d.name,
                d.login
            );
        }
        if held > 0 {
            tracing::info!(
                domains = held,
                max_connections = sum,
                "database: one login per plugin domain"
            );
        }
        Ok(())
    }

    /// Closes every pool.
    pub(crate) async fn close(&self) {
        for d in &self.domains {
            d.pool.close().await;
        }
        self.core.close().await;
    }
}

/// Plugins that keep a LISTEN connection of their own beside their pool (spec 010 §2.3): the
/// compute plugin's command relay.
const OWN_LISTENERS: &[&str] = &["compute"];

/// Plugins one call holds a connection of each at once, each on its own plugin's pool: making a
/// resource (`resources`) asks the projects plugin (`projects`) for its project inside its
/// transaction, and a discovery adoption (`discovery`) holds its guard around that (spec 080 /
/// H59). A domain pool serving several of them needs as many connections, or every such call waits
/// for the pool's timeout.
const HELD_AT_ONCE: &[&str] = &["discovery", "resources", "projects"];

/// Why a domain pool of `per_domain` connections is too small for `domain`, whose running
/// plugins are `running`, if it is: it serves more of [`HELD_AT_ONCE`] than it has connections.
fn held_at_once_shortfall(domain: &str, running: &[&str], per_domain: u32) -> Option<String> {
    let held: Vec<&str> = HELD_AT_ONCE
        .iter()
        .copied()
        .filter(|plugin| running.contains(plugin))
        .collect();
    let need = u32::try_from(held.len()).unwrap_or(u32::MAX);
    (need > per_domain).then(|| {
        format!(
            "ONE_DB_DOMAINS puts {} in domain `{domain}`, but \
             ONE_DB_PLUGIN_MAX_CONNECTIONS={per_domain} gives its pool fewer than the {need} \
             connections one call holds there at once (making a resource asks for its project \
             inside its transaction, and an adoption holds its guard around that). Giving each \
             of them a domain of its own is usually the cheaper fix; raising \
             ONE_DB_PLUGIN_MAX_CONNECTIONS to {need} also works, but it raises every domain's \
             pool (D·m connections in all)",
            held.join(", ")
        )
    })
}

/// The most client connections one process can hold: the core pool, each domain pool, and the
/// LISTEN connections beside them (`listens`: the program engine's worker's, and one per running
/// plugin of [`OWN_LISTENERS`]; the fan-out's LISTEN is one of the core pool's) (spec 010 §2.3).
pub(crate) fn connection_sum(core: u32, domains: usize, per_domain: u32, listens: usize) -> u64 {
    u64::from(core)
        + u64::try_from(domains).unwrap_or(u64::MAX) * u64::from(per_domain)
        + u64::try_from(listens).unwrap_or(u64::MAX)
}

/// Migrations at boot. In `off`, applied as today. In a role mode: applied as the migrator when
/// `ONE_DB_MIGRATE_URL` is set; then (either way) the runtime checks that every migration is
/// applied and the roles match this build, and refuses to start otherwise.
pub(crate) async fn prepare(
    config: &Config,
    plan: Option<&RolePlan>,
    pools: &Pools,
) -> anyhow::Result<()> {
    let Some(plan) = plan else {
        return crate::composition::migrate(&pools.core).await;
    };
    if config.db_roles.migrate_url.is_some() {
        migrate(config, plan, false, false).await?;
    }
    let sets = crate::composition::migration_sets();
    let pending = ever_one_db::pending(&pools.core, &sets)
        .await
        .context("check that migrations are applied")?;
    if !pending.is_empty() {
        anyhow::bail!(
            "{} migration(s) not applied; run `ever-one migrate` with ONE_DB_MIGRATE_URL first: {}",
            pending.len(),
            pending.join("; ")
        );
    }
    if !roles::plan_is_current(&pools.core, plan).await? {
        anyhow::bail!(
            "the database roles were set up for another build or ONE_DB_DOMAINS: run \
             `ever-one migrate` with ONE_DB_MIGRATE_URL first"
        );
    }
    Ok(())
}

/// `ever-one migrate` in a role mode: reconcile, then every set as its schema's owner, as the
/// migrator (`ONE_DB_MIGRATE_URL`; without a password there, the derived one).
pub(crate) async fn migrate(
    config: &Config,
    plan: &RolePlan,
    rotate_passwords: bool,
    dry_run: bool,
) -> anyhow::Result<roles::MigrateReport> {
    let db_roles = &config.db_roles;
    let url = db_roles
        .migrate_url
        .as_deref()
        .context("ONE_DB_MIGRATE_URL is not set: in a role mode migrations run as the migrator")?;
    let key = db_roles.key()?;
    let options = url_options(url, &plan.names.migrator(), key, "ever-one/migrate")?;
    let pool = ever_one_db::connect_with(options, 2, None, false)
        .await
        .context("connect as the migrator (ONE_DB_MIGRATE_URL)")?;
    let sets = crate::composition::migration_sets();
    let report = roles::migrate(
        &pool,
        plan,
        &sets,
        &ReconcileOptions {
            dry_run,
            rotate_passwords,
            key: Some(key),
        },
    )
    .await;
    pool.close().await;
    let report = report.context("migrate as the migrator")?;
    for statement in &report.roles.statements {
        tracing::info!(%statement, "database roles");
    }
    for orphan in &report.roles.orphans {
        tracing::warn!(role = %orphan, "a role under the prefix this build does not use (kept)");
    }
    for applied in report.applied.iter().filter(|a| !a.applied.is_empty()) {
        tracing::info!(schema = %applied.schema, applied = ?applied.applied, "migrations applied");
    }
    Ok(report)
}

/// `ever-one db-roles …`.
#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Print the roles, memberships and domains this build and configuration want.
    Plan,
    /// Reconcile roles and grants as the migrator (`ONE_DB_MIGRATE_URL`) without migrating.
    Apply {
        /// Print the statements and run none.
        #[arg(long)]
        dry_run: bool,
        /// Set every login's password again from `ONE_DB_ROLE_KEY` (then restart every process).
        #[arg(long)]
        rotate_passwords: bool,
    },
    /// Once per database, as a superuser (`ONE_DB_ADMIN_URL`): create the migrator and the roles,
    /// hand every object to its owner role, and keep the previous owner working (the legacy
    /// bridge) so `ONE_DB_ROLES=off` stays a restart away. Safe to re-run.
    Bootstrap {
        /// The previous owner (default: whoever owns `one_migrations`).
        #[arg(long)]
        legacy: Option<String>,
        /// Print the statements and run none.
        #[arg(long)]
        dry_run: bool,
    },
    /// As a superuser: revoke the legacy bridge (rolling back to `off` then needs `revert`).
    RetireLegacy {
        /// The bridged role (default: every role outside the plan that has the bridge).
        #[arg(long)]
        legacy: Option<String>,
        /// Also stop that role logging in.
        #[arg(long)]
        nologin: bool,
        /// Print the statements and run none.
        #[arg(long)]
        dry_run: bool,
    },
    /// As a superuser: give every object back to one role (`REASSIGN OWNED`), the state before
    /// bootstrap. Then run with `ONE_DB_ROLES=off` and `DATABASE_URL` as that role.
    Revert {
        /// The role to own everything again.
        #[arg(long)]
        to: String,
        /// Print the statement and run none.
        #[arg(long)]
        dry_run: bool,
    },
    /// Break-glass: print one login's derived password.
    Password {
        /// The login role (`one_login_core`, `one_migrator`, …).
        role: String,
    },
}

fn print(value: &serde_json::Value) -> anyhow::Result<()> {
    std::io::stdout()
        .write_all(format!("{}\n", serde_json::to_string_pretty(value)?).as_bytes())
        .context("write the report")
}

async fn admin(config: &Config) -> anyhow::Result<PgPool> {
    let url = config
        .db_roles
        .admin_url
        .as_deref()
        .context("ONE_DB_ADMIN_URL is not set (a superuser, for this command only)")?;
    ever_one_db::connect(url, 1)
        .await
        .context("connect as ONE_DB_ADMIN_URL")
}

/// Runs `ever-one db-roles <action>`.
pub(crate) async fn command(config: &Config, action: Action) -> anyhow::Result<()> {
    let plan = plan(&config.db_roles)?;
    match action {
        Action::Plan => print(&describe(&plan, config)),
        Action::Apply {
            dry_run,
            rotate_passwords,
        } => {
            let key = config.db_roles.key()?;
            let url = config
                .db_roles
                .migrate_url
                .as_deref()
                .context("ONE_DB_MIGRATE_URL is not set")?;
            let options = url_options(url, &plan.names.migrator(), key, "ever-one/migrate")?;
            let pool = ever_one_db::connect_with(options, 1, None, false).await?;
            let mut conn = pool.acquire().await?;
            let report = roles::reconcile(
                &mut conn,
                &plan,
                &ReconcileOptions {
                    dry_run,
                    rotate_passwords,
                    key: Some(key),
                },
            )
            .await;
            drop(conn);
            pool.close().await;
            let report = report?;
            print(&json!({
                "dry_run": dry_run,
                "statements": report.statements,
                "orphans": report.orphans,
            }))
        }
        Action::Bootstrap { legacy, dry_run } => {
            let key = config.db_roles.key()?;
            let pool = admin(config).await?;
            let mut conn = pool.acquire().await?;
            let report = roles::bootstrap(&mut conn, &plan, key, legacy.as_deref(), dry_run).await;
            drop(conn);
            pool.close().await;
            let report = report?;
            print(&json!({
                "dry_run": dry_run,
                "legacy": report.legacy,
                "statements": report.statements,
                "orphans": report.orphans,
                "next": "ever-one migrate (ONE_DB_ROLES, ONE_DB_ROLE_KEY and ONE_DB_MIGRATE_URL set)",
            }))
        }
        Action::RetireLegacy {
            legacy,
            nologin,
            dry_run,
        } => {
            let pool = admin(config).await?;
            let mut conn = pool.acquire().await?;
            let done =
                roles::retire_legacy(&mut conn, &plan, legacy.as_deref(), nologin, dry_run).await;
            drop(conn);
            pool.close().await;
            print(&json!({ "dry_run": dry_run, "statements": done? }))
        }
        Action::Revert { to, dry_run } => {
            let pool = admin(config).await?;
            let mut conn = pool.acquire().await?;
            let done = roles::revert(&mut conn, &plan, &to, dry_run).await;
            drop(conn);
            pool.close().await;
            print(&json!({
                "dry_run": dry_run,
                "statements": done?,
                "next": format!("ONE_DB_ROLES=off with DATABASE_URL as `{to}`"),
            }))
        }
        Action::Password { role } => {
            let key = config.db_roles.key()?;
            anyhow::ensure!(
                plan.roles.iter().any(|r| r.login && r.name == role),
                "`{role}` is not a login role of this plan (see `ever-one db-roles plan`)"
            );
            std::io::stdout()
                .write_all(format!("{}\n", roles::derive_password(key, &role)).as_bytes())
                .context("write the password")
        }
    }
}

/// The plan as `ever-one db-roles plan` prints it.
fn describe(plan: &RolePlan, config: &Config) -> serde_json::Value {
    let roles = &config.db_roles;
    json!({
        "mode": roles.mode.as_str(),
        "prefix": plan.names.prefix(),
        "core_login": plan.core_login(roles.mode),
        "migrator": plan.names.migrator(),
        "plugins": plan.plugins.iter().map(|p| json!({
            "id": p.id,
            "schema": p.schema,
            "owner": p.owner,
            "app": p.app,
            "core_access": p.core_access.iter().map(|a| a.name()).collect::<Vec<_>>(),
            "domain": p.domain,
        })).collect::<Vec<_>>(),
        "domains": plan.domains.iter().map(|d| json!({
            "name": d.name,
            "login": d.login,
            "plugins": d.plugins,
        })).collect::<Vec<_>>(),
        "roles": plan.roles.iter().map(|r| json!({ "name": r.name, "login": r.login })).collect::<Vec<_>>(),
        "memberships": plan.memberships.iter().map(|m| json!({
            "role": m.role,
            "member": m.member,
            "admin": m.admin,
            "inherit": m.inherit,
            "set": m.set,
        })).collect::<Vec<_>>(),
        "max_connections_per_process": connection_sum(
            config.db_max_connections,
            if roles.mode == RoleMode::Isolated { plan.domains.len() } else { 0 },
            roles.plugin_max_connections,
            1 + OWN_LISTENERS.len(),
        ),
    })
}

/// A scratch database with its own random role prefix, for `loadtest --db-roles` and the e2e
/// proofs: created beside the admin URL's database, bootstrapped, migrated as the migrator, and
/// dropped with every role under its prefix afterwards (roles belong to the whole cluster).
pub(crate) struct RoleScratch {
    admin_url: String,
    /// The scratch database's name.
    pub(crate) database: String,
    /// Its role names (a random prefix).
    pub(crate) names: RoleNames,
    /// The key its logins' passwords derive from.
    pub(crate) key: RoleKey,
    /// The scratch database, as the admin.
    pub(crate) admin_db: url::Url,
}

impl RoleScratch {
    /// Creates the database (the admin needs `CREATEDB`; provisioning needs a superuser).
    pub(crate) async fn create(admin_url: &str, label: &str) -> anyhow::Result<Self> {
        let id = ulid::Ulid::new().to_string().to_lowercase();
        let prefix = format!("t{}", &id[id.len() - 10..]);
        let database = format!("one_{label}_{prefix}");
        let mut admin_db = url::Url::parse(admin_url).context("the admin URL is not a URL")?;
        admin_db.set_path(&format!("/{database}"));
        let names = RoleNames::new(&prefix)?;
        let pool = ever_one_db::connect(admin_url, 1).await?;
        // Generated identifiers (letters, digits, `_`): nothing to escape.
        let created = sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
            .execute(&pool)
            .await;
        pool.close().await;
        created.context("create a scratch database (the role needs CREATEDB)")?;
        Ok(Self {
            admin_url: admin_url.to_owned(),
            database,
            names,
            key: RoleKey::generate()?,
            admin_db,
        })
    }

    /// A database of a given name and prefix that outlives the run (the e2e suite's
    /// `one_e2e_<mode>`, beside the developer's own), created when missing and never dropped.
    #[cfg(test)]
    pub(crate) async fn named(
        admin_url: &str,
        database: &str,
        prefix: &str,
        key: RoleKey,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            database
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "`{database}` is not a plain database name"
        );
        let names = RoleNames::new(prefix)?;
        let mut admin_db = url::Url::parse(admin_url).context("the admin URL is not a URL")?;
        admin_db.set_path(&format!("/{database}"));
        let pool = ever_one_db::connect(admin_url, 1).await?;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(database)
                .fetch_one(&pool)
                .await?;
        if !exists {
            let created = sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
                .execute(&pool)
                .await;
            // Another process may have created it meanwhile (42P04): that is the same outcome.
            if let Err(e) = created
                && e.as_database_error()
                    .and_then(sqlx::error::DatabaseError::code)
                    .as_deref()
                    != Some("42P04")
            {
                pool.close().await;
                return Err(e).context("create the role database");
            }
        }
        pool.close().await;
        Ok(Self {
            admin_url: admin_url.to_owned(),
            database: database.to_owned(),
            names,
            key,
            admin_db,
        })
    }

    /// The scratch database as `user`, with no password (the derived one is used).
    pub(crate) fn url_as(&self, user: &str) -> String {
        let mut url = self.admin_db.clone();
        let _ = url.set_username(user);
        let _ = url.set_password(None);
        url.to_string()
    }

    /// A configuration for this database in `mode`, connecting as the core login; everything
    /// else comes from `base`. It does not migrate at boot (see [`RoleScratch::provision`]).
    pub(crate) fn config(&self, base: &Config, mode: RoleMode, domains: DomainMap) -> Config {
        let mut config = base.clone();
        config.database_url = match mode {
            RoleMode::Off => self.admin_db.to_string(),
            RoleMode::Split => self.url_as(&self.names.login_all()),
            RoleMode::Isolated => self.url_as(&self.names.login_core()),
        };
        config.db_roles = DbRolesConfig {
            mode,
            key: Some(self.key.clone()),
            prefix: self.names.prefix().to_owned(),
            migrate_url: None,
            admin_url: Some(self.admin_db.to_string()),
            plugin_url: None,
            domains,
            ..base.db_roles.clone()
        };
        config
    }

    /// Bootstraps the database as the admin (the previous owner, if anything was migrated in
    /// `off`, keeps the legacy bridge) and migrates it as the migrator.
    pub(crate) async fn provision(&self, config: &Config) -> anyhow::Result<()> {
        let plan = plan(&config.db_roles)?;
        let pool = ever_one_db::connect(self.admin_db.as_str(), 1).await?;
        let mut conn = pool.acquire().await?;
        let bootstrapped = roles::bootstrap(&mut conn, &plan, &self.key, None, false).await;
        drop(conn);
        pool.close().await;
        bootstrapped.context("bootstrap the scratch database")?;
        let mut migrating = config.clone();
        migrating.db_roles.migrate_url = Some(self.url_as(&self.names.migrator()));
        migrate(&migrating, &plan, false, false).await?;
        Ok(())
    }

    /// Drops the database and every role under the prefix.
    pub(crate) async fn drop_all(&self) {
        let Ok(pool) = ever_one_db::connect(&self.admin_url, 1).await else {
            tracing::warn!(database = %self.database, "scratch: drop it and its roles by hand");
            return;
        };
        let dropped = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.database
        )))
        .execute(&pool)
        .await;
        if let Err(e) = dropped {
            tracing::warn!(database = %self.database, error = %e, "scratch: drop it by hand");
        }
        let names: Vec<String> =
            sqlx::query_scalar("SELECT rolname::text FROM pg_roles WHERE rolname LIKE $1")
                .bind(format!("{}\\_%", self.names.prefix()))
                .fetch_all(&pool)
                .await
                .unwrap_or_default();
        if !names.is_empty() {
            let list = names
                .iter()
                .map(|n| format!("\"{n}\""))
                .collect::<Vec<_>>()
                .join(", ");
            if let Err(e) = sqlx::query(sqlx::AssertSqlSafe(format!("DROP ROLE IF EXISTS {list}")))
                .execute(&pool)
                .await
            {
                tracing::warn!(prefix = %self.names.prefix(), error = %e, "scratch: drop its roles by hand");
            }
        }
        pool.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::{connection_sum, held_at_once_shortfall};

    /// A domain that serves two or three of the plugins one call holds a connection of each at once
    /// needs as many connections, discovery or not; one plugin a domain (the default map) runs on
    /// any pool.
    #[test]
    fn a_domain_pool_smaller_than_what_one_call_holds_there_is_refused() {
        for alone in ["discovery", "resources", "projects", "logs"] {
            assert_eq!(held_at_once_shortfall(alone, &[alone], 1), None, "{alone}");
        }
        let without_discovery = held_at_once_shortfall("model", &["resources", "projects"], 1)
            .expect("a resource's creation holds two connections there");
        assert!(
            without_discovery.contains("resources, projects")
                && without_discovery.contains("`model`")
                && without_discovery.contains("ONE_DB_PLUGIN_MAX_CONNECTIONS=1")
                && without_discovery.contains("the 2 connections")
                && without_discovery.contains("a domain of its own is usually the cheaper fix")
                && without_discovery.contains("raises every domain's pool (D·m connections"),
            "{without_discovery}"
        );
        assert_eq!(
            held_at_once_shortfall("model", &["resources", "projects"], 2),
            None
        );
        let all = ["logs", "projects", "discovery", "resources"];
        let three = held_at_once_shortfall("shared", &all, 2).expect("an adoption holds three");
        assert!(
            three.contains("discovery, resources, projects") && three.contains("the 3 connections"),
            "{three}"
        );
        assert_eq!(held_at_once_shortfall("shared", &all, 3), None);
        assert!(held_at_once_shortfall("guard", &["discovery", "projects"], 1).is_some());
        assert!(held_at_once_shortfall("guard", &["discovery", "resources"], 1).is_some());
    }

    /// The names [`super::HELD_AT_ONCE`] counts are this build's plugins: a rename does not
    /// silently turn the check off.
    #[cfg(all(
        feature = "plugin-discovery",
        feature = "plugin-resources",
        feature = "plugin-projects"
    ))]
    #[test]
    fn the_plugins_held_at_once_are_this_builds() {
        let assembled = crate::composition::plugins();
        let ids: Vec<&str> = assembled
            .iter()
            .map(|a| a.plugin.manifest().id.as_str())
            .collect();
        for plugin in super::HELD_AT_ONCE {
            assert!(
                ids.contains(plugin),
                "{plugin} is not a plugin of this build"
            );
        }
    }

    #[test]
    fn the_budget_counts_every_pool_and_listen() {
        assert_eq!(
            connection_sum(4, 0, 1, 1),
            5,
            "off and split: the core and LISTEN"
        );
        assert_eq!(
            connection_sum(4, 36, 1, 1),
            41,
            "spec 010 §2.4, one process"
        );
        assert_eq!(connection_sum(20, 36, 2, 1), 93);
        assert_eq!(
            connection_sum(4, 36, 1, 2),
            42,
            "the compute relay's own LISTEN"
        );
    }

    #[test]
    fn this_build_has_a_role_plan() {
        let plan = super::plan(&crate::config::DbRolesConfig::off()).unwrap();
        assert!(plan.roles.iter().all(|r| r.name.len() <= 63));
        for p in &plan.plugins {
            assert!(
                plan.domain_of(&p.id).is_some(),
                "{} has no domain in the default map",
                p.id
            );
        }
    }
}
