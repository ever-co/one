//! [`PostgresEngine`]: the `postgres` catalogue and its compile to a node workload (spec 035 /
//! H14 decision 10, plan §4).
//!
//! A database runs as one process of upstream's image, by digest:
//! - its data on a named volume at `/var/lib/postgresql`, under `PGDATA=/var/lib/postgresql/<major>/docker`
//!   (PostgreSQL 18's own layout, kept for every major so a `pg_upgrade --link` to the next one
//!   stays on the same volume, decision 33);
//! - `postgresql.conf` and `pg_hba.conf` as read-only files the driver writes from the sizes;
//! - `pg_isready` over TCP as the startup, liveness and readiness probes (the image's first-run
//!   server listens only on its socket, so a database is never ready before its first run ends);
//! - one copy that never runs twice (`singleton`: the target stops the old one before the new one
//!   starts, decision 10), restarted always, stopped with `SIGINT` (a fast shutdown).
//!
//! The ops run inside the process through the target's `exec` (decision 2): `psql` on the
//! container's socket, which only that `exec` reaches. Roles, rotation's two halves and temporary
//! logins are [`crate::roles`]'.

use std::collections::BTreeMap;

use ever_one_database_engine_api::{
    Catalog, DatabaseEngine, DbCtx, DbSpec, EngineOp, HealthCheck, Mode, OpExec, OpRole, Preamble,
    Problem, RoleDiff, RoleNames, RoleSpec, RotateStep, Slot, TempLogin, UrlMode, UrlParts,
    resolve, unsupported,
};
use ever_one_deploy_api::workload::{
    EnvVar, Exposure, FileMount, ImageRef, Mount, Port, Probe, ProbeKind, Probes, Process,
    Protocol, ResourceLimits, RestartPolicy, RuntimeOptions, SecretRef, Workload, WorkloadVolume,
};

/// The catalogue, as shipped.
pub const CATALOG: &str = include_str!("../catalog.toml");

/// The engine's id.
pub const ENGINE: &str = "postgres";

/// The platform's superuser, made by the image's first run (decision 15: never a workspace's).
pub const ADMIN: &str = "ever_admin";

/// The read-only monitoring login (decision 28).
pub const MONITOR: &str = "ever_monitor";

/// Where the data volume is mounted.
const DATA_MOUNT: &str = "/var/lib/postgresql";

/// Where the driver's configuration files are mounted.
const CONF: &str = "/etc/postgresql/postgresql.conf";
const HBA: &str = "/etc/postgresql/pg_hba.conf";

/// How `op` runs through the target's `exec`: `Sql` as a psql script on the
/// container's socket, as the platform's superuser, with nothing echoed (`-X` reads no
/// `~/.psqlrc`; `ECHO=none`; no `-a` or `-e`), stopping at the first error; the op runner's
/// preamble (`\setenv`) comes first on standard input. A `Cli` op runs as it is; one that reads
/// an environment reference waits for an `exec` that carries one (H04 decision 12).
///
/// # Errors
/// A `Cli` op with environment references.
pub fn op_exec(op: &EngineOp) -> Result<OpExec, Vec<Problem>> {
    match op {
        EngineOp::Sql {
            statements,
            database,
            ..
        } => Ok(OpExec {
            process: PROCESS.to_owned(),
            argv: [
                "psql",
                "-X",
                "-q",
                "-v",
                "ON_ERROR_STOP=1",
                "-v",
                "ECHO=none",
                "-U",
                ADMIN,
                "-d",
                database.as_deref().unwrap_or("postgres"),
            ]
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
            script: script(statements),
            preamble: Preamble::PsqlSetenv,
        }),
        EngineOp::Cli { argv, env_refs } if env_refs.is_empty() => Ok(OpExec {
            process: PROCESS.to_owned(),
            argv: argv.clone(),
            script: String::new(),
            preamble: Preamble::PsqlSetenv,
        }),
        EngineOp::Cli { argv, .. } => Err(vec![Problem::new(
            "/ops",
            format!(
                "`{}` reads an environment reference, which reaches a command only once the target's `exec` carries one (H04 decision 12)",
                argv.first().map_or("", String::as_str)
            ),
        )]),
    }
}

/// A psql script from an op's statements: a meta-command or a `\gexec` line stands
/// as it is, any other statement gets its `;`, one per line.
#[must_use]
pub fn script(statements: &[String]) -> String {
    statements
        .iter()
        .map(|s| {
            if s.starts_with('\\') || s.ends_with("\\gexec") {
                format!("{s}\n")
            } else {
                format!("{s};\n")
            }
        })
        .collect()
}

/// The process the database runs as on a node (and its ops run in).
pub const PROCESS: &str = "postgres";

/// The PostgreSQL driver.
#[derive(Debug, Clone)]
pub struct PostgresEngine {
    catalogs: Vec<Catalog>,
}

impl PostgresEngine {
    /// The driver with its catalogue.
    ///
    /// # Errors
    /// The shipped catalogue does not read (a build defect the unit tests catch).
    pub fn new() -> Result<Self, String> {
        let catalog = Catalog::from_toml(CATALOG).map_err(|e| e.to_string())?;
        Ok(Self {
            catalogs: vec![catalog],
        })
    }

    pub(crate) fn postgres(&self) -> Result<&Catalog, Vec<Problem>> {
        self.catalog(ENGINE).ok_or_else(|| {
            vec![Problem::new(
                "/engine",
                "this driver serves `postgres` only",
            )]
        })
    }
}

/// The sizes `postgresql.conf` derives from the memory a database is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tuning {
    /// `max_connections`.
    pub max_connections: u32,
    /// `shared_buffers`, MiB.
    pub shared_buffers_mib: u32,
    /// `effective_cache_size`, MiB.
    pub effective_cache_mib: u32,
    /// `maintenance_work_mem`, MiB.
    pub maintenance_mib: u32,
    /// `work_mem`, MiB.
    pub work_mib: u32,
    /// `/dev/shm`, MiB (parallel queries' dynamic shared memory).
    pub shm_mib: u32,
}

impl Tuning {
    /// The usual starting points for `memory_mib`: a quarter for shared buffers, three quarters
    /// assumed cached, a connection per 10 MiB (25 to 400), work memory shared by three sorts
    /// per connection (4 MiB at least).
    #[must_use]
    pub fn for_memory(memory_mib: u32) -> Self {
        let memory = memory_mib.max(128);
        let shared = memory / 4;
        let max_connections = (memory / 10).clamp(25, 400);
        Self {
            max_connections,
            shared_buffers_mib: shared,
            effective_cache_mib: memory / 4 * 3,
            maintenance_mib: (memory / 16).clamp(16, 2048),
            work_mib: ((memory - shared) / (max_connections * 3)).max(4),
            shm_mib: shared.max(64),
        }
    }
}

/// `postgresql.conf` for a database of `flavour` given `memory_mib`.
#[must_use]
pub fn postgresql_conf(flavour: &str, memory_mib: u32, port: u16) -> String {
    let t = Tuning::for_memory(memory_mib);
    // TimescaleDB loads at start or not at all (decision 25: a preload extension), and it sends
    // telemetry unless told not to: a managed database sends nothing out.
    let (preload, timescale) = if flavour == "timescale" {
        (
            "pg_stat_statements,timescaledb",
            "timescaledb.telemetry_level = off
",
        )
    } else {
        ("pg_stat_statements", "")
    };
    format!(
        "# Written by Ever One's db-postgres driver (spec 035 / H14). Read-only in the container: a
# change is a new release.
listen_addresses = '*'
port = {port}
hba_file = '{HBA}'
max_connections = {}
shared_buffers = '{}MB'
effective_cache_size = '{}MB'
maintenance_work_mem = '{}MB'
work_mem = '{}MB'
password_encryption = 'scram-sha-256'
shared_preload_libraries = '{preload}'
dynamic_shared_memory_type = posix
wal_level = replica
max_wal_size = '1GB'
log_destination = 'stderr'
logging_collector = off
log_timezone = 'UTC'
timezone = 'UTC'
{timescale}",
        t.max_connections,
        t.shared_buffers_mib,
        t.effective_cache_mib,
        t.maintenance_mib,
        t.work_mib
    )
}

/// `pg_hba.conf`: the socket (reached only through the target's `exec`, decision 2) and the
/// environment network with a password (decision 10). Public exposure adds `hostssl` rules for
/// the edge's forwarder (decision 22).
pub const PG_HBA: &str = "# Written by Ever One's db-postgres driver (spec 035 / H14).
# TYPE  DATABASE  USER  ADDRESS    METHOD
local   all       all              trust
host    all       all   0.0.0.0/0  scram-sha-256
host    all       all   ::/0       scram-sha-256
";

/// A custom image by digest (`registry/repository@sha256:…`), as `image_override` names it.
fn image_of(reference: &str) -> Option<ImageRef> {
    let (name, digest) = reference.split_once('@')?;
    let (registry, repository) = name.split_once('/')?;
    let hex = digest.strip_prefix("sha256:")?;
    (registry.contains('.') || registry.contains(':') || registry == "localhost")
        .then_some(())
        .filter(|()| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|()| ImageRef {
            registry: registry.to_owned(),
            repository: repository.to_owned(),
            digest: digest.to_owned(),
        })
}

/// The image's environment: the platform's superuser (decision 15, its password by reference
/// only), the data directory under the volume, and checksums on the first run.
fn engine_env(major: &str, admin: SecretRef) -> Vec<EnvVar> {
    vec![
        plain("POSTGRES_USER", ADMIN),
        plain("POSTGRES_DB", "postgres"),
        plain("PGDATA", format!("{DATA_MOUNT}/{major}/docker")),
        plain("POSTGRES_INITDB_ARGS", "--data-checksums"),
        EnvVar {
            name: "POSTGRES_PASSWORD".to_owned(),
            value: None,
            secret_ref: Some(admin),
            resource_ref: None,
        },
    ]
}

/// A plain value.
fn plain(name: &str, value: impl Into<String>) -> EnvVar {
    EnvVar {
        name: name.to_owned(),
        value: Some(value.into()),
        secret_ref: None,
        resource_ref: None,
    }
}

/// `pg_isready` against the TCP listener.
fn ready_argv(port: u16) -> Vec<String> {
    [
        "pg_isready",
        "-q",
        "-h",
        "127.0.0.1",
        "-p",
        &port.to_string(),
        "-U",
        ADMIN,
        "-d",
        "postgres",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

fn probe(argv: &[String], period: u32, failures: u32) -> Probe {
    Probe {
        kind: ProbeKind::Exec,
        port: None,
        path: None,
        command: argv.to_vec(),
        period_seconds: period,
        timeout_seconds: 5,
        failure_threshold: failures,
    }
}

/// A Postgres identifier, quoted.
pub(crate) fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A Postgres string literal.
pub(crate) fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn admin_sql(statements: Vec<String>, password: Option<&SecretRef>) -> EngineOp {
    EngineOp::Sql {
        statements,
        as_role: OpRole::Admin,
        database: None,
        env_refs: password
            .map(|p| BTreeMap::from([("PW".to_owned(), p.clone())]))
            .unwrap_or_default(),
    }
}

impl DatabaseEngine for PostgresEngine {
    /// A dump connects as the platform's admin (spec 036 / H15).
    fn backup_login(&self, _spec: &DbSpec) -> Option<String> {
        Some(ADMIN.to_owned())
    }

    fn catalogs(&self) -> &[Catalog] {
        &self.catalogs
    }

    fn compile(&self, spec: &DbSpec, cx: &DbCtx) -> Result<Workload, Vec<Problem>> {
        let catalog = self.postgres()?;
        // Decision 12: an attached database runs no process of its own; its cluster
        // render is all of it, which placement takes only onto the fleet's target.
        if spec.mode == Mode::Attach {
            return Ok(Workload::default());
        }
        // The image's first run makes the superuser only with a password: without one it would
        // never start.
        let admin = cx.credentials.admin.clone().ok_or_else(|| {
            vec![Problem::new(
                "",
                "the platform's superuser needs a password reference (decision 15)",
            )]
        })?;
        let resolved = resolve(spec, catalog, cx.today)?;
        let image = match &spec.image_override {
            Some(custom) => image_of(custom).ok_or_else(|| {
                vec![Problem::new(
                    "/image_override",
                    "a custom image is named by digest: `registry.example.com/team/postgres@sha256:<64 hex>`",
                )]
            })?,
            None => resolved.image,
        };
        let port = catalog.port;
        let ready = ready_argv(port);
        let tuning = Tuning::for_memory(resolved.memory_mib);
        let file = |path: &str, content: String| FileMount {
            mount_path: path.to_owned(),
            mode: 0o444,
            uid: None,
            gid: None,
            content: Some(content),
            secret_ref: None,
            certificate: None,
        };
        let process = Process {
            name: PROCESS.to_owned(),
            image,
            command: Vec::new(),
            args: ["postgres", "-c", &format!("config_file={CONF}")]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            env: engine_env(&resolved.major, admin),
            ports: vec![Port {
                name: "postgres".to_owned(),
                port,
                protocol: Protocol::Tcp,
                expose: Exposure::Internal,
            }],
            probes: Probes {
                // The first run (initdb) and a crash recovery may take minutes.
                startup: Some(probe(&ready, 5, 120)),
                liveness: Some(probe(&ready, 10, 6)),
                readiness: Some(probe(&ready, 5, 3)),
            },
            resources: ResourceLimits {
                cpu_millis: resolved.cpu_millis,
                memory_mib: resolved.memory_mib,
                ephemeral_mib: None,
                gpu: None,
            },
            replicas: 1,
            restart: RestartPolicy::Always,
            mounts: vec![Mount::new("data", DATA_MOUNT)],
            user: None,
            termination_grace_seconds: 60,
            files: vec![
                file(
                    CONF,
                    postgresql_conf(&resolved.flavour, resolved.memory_mib, port),
                ),
                file(HBA, PG_HBA.to_owned()),
            ],
            autoscale: None,
            runtime: Some(RuntimeOptions {
                shm_mib: Some(tuning.shm_mib),
                stop_signal: Some("SIGINT".to_owned()),
                ..RuntimeOptions::default()
            }),
            // Decision 10: never two engines on one volume.
            singleton: true,
            depends_on: Vec::new(),
            metrics: None,
            reach: None,
        };
        Ok(Workload {
            processes: vec![process],
            routes: Vec::new(),
            l4_routes: Vec::new(),
            volumes: vec![WorkloadVolume::named(
                "data",
                None,
                Some(resolved.storage_gib.saturating_mul(1024)),
            )],
            jobs: Vec::new(),
            depends_on: Vec::new(),
            render: None,
            cluster_objects: Vec::new(),
            app_network: None,
            app_host: None,
            internal_host: None,
        })
    }

    fn health_check(&self, _spec: &DbSpec) -> HealthCheck {
        HealthCheck {
            argv: ready_argv(self.catalog(ENGINE).map_or(5432, |c| c.port)),
        }
    }

    /// Each logical database (made once), closed to `PUBLIC` (decision 14), and the monitoring
    /// login in `pg_monitor` (decision 28). Every statement may run again: a database or login
    /// that exists is left as it is.
    fn bootstrap_ops(&self, spec: &DbSpec, cx: &DbCtx) -> Vec<EngineOp> {
        let mut statements = Vec::new();
        for logical in spec.logical(&cx.resource) {
            statements.push(format!(
                "SELECT {} WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = {})\\gexec",
                literal(&format!("CREATE DATABASE {}", ident(&logical.name))),
                literal(&logical.name)
            ));
            statements.push(format!(
                "REVOKE CONNECT, TEMPORARY ON DATABASE {} FROM PUBLIC",
                ident(&logical.name)
            ));
        }
        let mut ops = vec![admin_sql(statements, None)];
        if let Some(monitor) = &cx.credentials.monitor {
            ops.push(admin_sql(
                vec![
                    "\\getenv pw PW".to_owned(),
                    format!(
                        "SELECT format('CREATE ROLE %I LOGIN', {}) WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = {})\\gexec",
                        literal(MONITOR),
                        literal(MONITOR)
                    ),
                    format!("ALTER ROLE {} WITH LOGIN PASSWORD :'pw'", ident(MONITOR)),
                    format!("GRANT pg_monitor TO {}", ident(MONITOR)),
                ],
                Some(monitor),
            ));
        }
        ops
    }

    fn role_ops(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        diff: &RoleDiff,
    ) -> Result<Vec<EngineOp>, Vec<Problem>> {
        crate::roles::role_ops(spec, cx, diff)
    }

    fn rotate_ops(
        &self,
        _spec: &DbSpec,
        cx: &DbCtx,
        role: &RoleSpec,
        to: Slot,
        step: RotateStep,
    ) -> Result<Vec<EngineOp>, Vec<Problem>> {
        crate::roles::rotate_ops(cx, role, to, step)
    }

    fn temp_login_ops(
        &self,
        _spec: &DbSpec,
        _cx: &DbCtx,
        login: &TempLogin,
    ) -> Result<Vec<EngineOp>, Vec<Problem>> {
        Ok(crate::roles::temp_login_ops(login))
    }

    fn drop_login_ops(&self, _spec: &DbSpec, _cx: &DbCtx, login: &str) -> Vec<EngineOp> {
        crate::roles::drop_login_ops(login)
    }

    fn op_exec(&self, _spec: &DbSpec, op: &EngineOp) -> Result<OpExec, Vec<Problem>> {
        op_exec(op)
    }

    fn cluster_operator(&self, _engine: &str) -> Option<&'static str> {
        Some("cloudnative-pg")
    }

    fn render_kubernetes(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
    ) -> Result<Option<Vec<serde_json::Value>>, Vec<Problem>> {
        if spec.mode == Mode::Attach {
            return crate::cluster::render_attach(spec, cx).map(Some);
        }
        crate::cluster::render(self, spec, cx).map(Some)
    }

    fn connection(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        role: &RoleSpec,
        slot: Slot,
        mode: UrlMode,
    ) -> Result<UrlParts, Vec<Problem>> {
        if mode != UrlMode::Direct {
            return Err(if spec.pooler {
                unsupported(&spec.engine, "pooled connections")
            } else {
                vec![Problem::new(
                    "/pooler",
                    "the pooler is off: only direct URLs",
                )]
            });
        }
        let database = role.database.clone().unwrap_or_default();
        let passwords = cx.credentials.role(role).ok_or_else(|| {
            vec![Problem::new(
                "/roles",
                format!("no password reference for `{}`", role.name),
            )]
        })?;
        Ok(UrlParts {
            scheme: "postgresql".to_owned(),
            user: RoleNames::of(&database, &role.name).login(slot).to_owned(),
            password: passwords.of(slot).clone(),
            host: cx.endpoint.host.clone(),
            port: cx.endpoint.port,
            database: Some(database),
            params: BTreeMap::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use ever_one_database_engine_api::{
        Credentials, DatabaseEngine, DbCtx, DbSpec, EngineOp, LogicalSpec, RoleKind, RolePasswords,
        RoleSpec, Slot, UrlMode,
    };
    use ever_one_deploy_api::workload::{ProbeKind, SecretRef, Workload};
    use ever_one_licences_api::Class;

    use super::{ADMIN, PostgresEngine, Tuning, image_of};

    fn engine() -> PostgresEngine {
        PostgresEngine::new().unwrap()
    }

    /// The contract's test context, with credentials named as the `databases` plugin names them.
    fn test_cx(resource: &str) -> DbCtx {
        let mut cx = ever_one_database_engine_api::testing::test_cx(resource);
        cx.credentials = Credentials {
            admin: Some(SecretRef::named("ADMIN")),
            monitor: Some(SecretRef::named("MONITOR")),
            roles: [(
                Credentials::key(resource, "app"),
                RolePasswords {
                    a: SecretRef::named("APP_A"),
                    b: SecretRef::named("APP_B"),
                },
            )]
            .into(),
        };
        cx
    }

    /// Decisions 4, 5 and 9 on the shipped catalogue: 15 to 18 with 18 the default, every
    /// image by digest and open today, the four flavours with their classes (`postgis` copyleft,
    /// the rest permissive, so Ever-managed capacity runs all of them), `timescale` from 16.
    #[test]
    fn the_catalogue_reads_with_its_flavours_and_classes() {
        let engine = engine();
        let catalog = engine.catalog("postgres").unwrap();
        assert_eq!(catalog.default_version, "18");
        assert_eq!(catalog.default_flavour, "standard");
        let today = test_cx("x").today;
        assert_eq!(
            catalog.open_majors("standard", today),
            ["15", "16", "17", "18"]
        );
        assert_eq!(catalog.open_majors("timescale", today), ["16", "17", "18"]);
        for image in &catalog.images {
            assert!(image.image_ref().is_some(), "by digest: {image:?}");
            assert!(
                image.version.starts_with(&format!("{}.", image.major)),
                "{image:?}"
            );
        }
        assert_eq!(catalog.class_of("standard"), Class::Permissive);
        assert_eq!(catalog.class_of("vector"), Class::Permissive);
        assert_eq!(catalog.class_of("timescale"), Class::Permissive);
        assert_eq!(catalog.class_of("postgis"), Class::Copyleft);
        assert!(
            catalog
                .flavour("postgis")
                .unwrap()
                .extensions
                .contains(&"postgis".to_owned())
        );
        assert!(
            catalog
                .flavour("vector")
                .unwrap()
                .extensions
                .contains(&"vector".to_owned())
        );
        assert!(
            !catalog
                .flavour("standard")
                .unwrap()
                .extensions
                .contains(&"vector".to_owned())
        );
    }

    /// Decision 10: the default database compiles to one process of the catalogue's image with
    /// its data on a named volume of the asked size, read-only configuration, `pg_isready` probes
    /// and the admin password by reference only; the workload passes the contract's own checks.
    #[test]
    fn a_database_compiles_to_one_postgres_process() {
        let engine = engine();
        let cx = test_cx("main");
        let mut spec = DbSpec::of("postgres");
        spec.storage_gib = Some(20);
        spec.memory_mib = Some(2048);
        let workload = engine.compile(&spec, &cx).unwrap();
        assert!(workload.problems().is_empty(), "{:?}", workload.problems());
        let pg = &workload.processes[0];
        let catalog = engine.catalog("postgres").unwrap();
        assert_eq!(
            pg.image,
            catalog
                .image("standard", "18")
                .unwrap()
                .image_ref()
                .unwrap()
        );
        assert!(
            pg.singleton && pg.replicas == 1,
            "never two engines on one volume"
        );
        assert_eq!(workload.volumes[0].size_mib, Some(20 * 1024));
        assert_eq!(pg.mounts[0].path, "/var/lib/postgresql");
        let env = |name: &str| pg.env.iter().find(|e| e.name == name).unwrap();
        assert_eq!(
            env("PGDATA").value.as_deref(),
            Some("/var/lib/postgresql/18/docker")
        );
        assert_eq!(env("POSTGRES_USER").value.as_deref(), Some(ADMIN));
        let password = env("POSTGRES_PASSWORD");
        assert_eq!(password.value, None, "a reference, never a value");
        assert_eq!(password.secret_ref.as_ref().unwrap().name, "ADMIN");
        let readiness = pg.probes.readiness.as_ref().unwrap();
        assert_eq!(readiness.kind, ProbeKind::Exec);
        assert_eq!(readiness.command[0], "pg_isready");
        assert!(
            readiness.command.contains(&"127.0.0.1".to_owned()),
            "over TCP"
        );
        let conf = pg
            .files
            .iter()
            .find(|f| f.mount_path.ends_with("postgresql.conf"))
            .unwrap();
        let conf = conf.content.as_deref().unwrap();
        assert!(conf.contains("shared_buffers = '512MB'"), "{conf}");
        assert!(
            conf.contains("hba_file = '/etc/postgresql/pg_hba.conf'"),
            "{conf}"
        );
        assert!(!conf.contains("timescaledb"), "{conf}");
        assert!(pg.files.iter().all(|f| f.mode == 0o444), "read-only");
        assert_eq!(pg.runtime.as_ref().unwrap().shm_mib, Some(512));
    }

    /// A major past its end of life still compiles, each flavour runs its own image,
    /// `timescaledb` is preloaded with its telemetry off, no superuser password reference compiles
    /// nothing, an extension the flavour lacks names the one that has it, a
    /// custom image must be by digest, and `attach` is not a workload.
    #[test]
    fn flavours_versions_and_refusals() {
        let engine = engine();
        let cx = test_cx("main");
        let catalog = engine.catalog("postgres").unwrap();
        for (flavour, major) in [("postgis", "17"), ("vector", "16"), ("timescale", "18")] {
            let mut spec = DbSpec::of("postgres");
            spec.flavour = Some(flavour.into());
            spec.version = Some(major.into());
            let pg = engine.compile(&spec, &cx).unwrap().processes.remove(0);
            assert_eq!(
                pg.image,
                catalog.image(flavour, major).unwrap().image_ref().unwrap(),
                "{flavour} {major}"
            );
            let conf = pg.files[0].content.clone().unwrap();
            assert_eq!(
                conf.contains("timescaledb"),
                flavour == "timescale",
                "{conf}"
            );
            assert_eq!(
                conf.contains("timescaledb.telemetry_level = off"),
                flavour == "timescale",
                "{conf}"
            );
        }

        let mut bare = cx.clone();
        bare.credentials.admin = None;
        let refused = engine.compile(&DbSpec::of("postgres"), &bare).unwrap_err();
        assert!(refused[0].message.contains("superuser"), "{refused:?}");

        let mut spec = DbSpec::of("postgres");
        spec.databases = vec![LogicalSpec {
            name: "maps".into(),
            extensions: vec!["postgis".into()],
        }];
        let refused = engine.compile(&spec, &cx).unwrap_err();
        assert!(
            refused[0].message.contains("flavour `postgis` carries it"),
            "{refused:?}"
        );

        let mut spec = DbSpec::of("postgres");
        spec.version = Some("15".into());
        spec.flavour = Some("timescale".into());
        let refused = engine.compile(&spec, &cx).unwrap_err();
        assert_eq!(refused[0].pointer, "/version", "{refused:?}");

        let mut spec = DbSpec::of("postgres");
        spec.image_override = Some("postgres:17".into());
        let refused = engine.compile(&spec, &cx).unwrap_err();
        assert_eq!(refused[0].pointer, "/image_override");
        let digest = format!("sha256:{}", "a".repeat(64));
        spec.image_override = Some(format!("registry.example.com/team/pg@{digest}"));
        let pg = engine.compile(&spec, &cx).unwrap().processes.remove(0);
        assert_eq!(pg.image.digest, digest);
        assert!(
            image_of(&format!("team/pg@{digest}")).is_none(),
            "a registry host"
        );

        let attach: DbSpec = serde_json::from_value(serde_json::json!({
            "engine": "postgres", "mode": "attach", "attach_cluster": "shared"
        }))
        .unwrap();
        assert_eq!(
            engine.compile(&attach, &cx).unwrap(),
            Workload::default(),
            "an attached database runs no process of its own"
        );
    }

    /// Sizes stay in range at both ends.
    #[test]
    fn tuning_follows_memory() {
        let small = Tuning::for_memory(256);
        assert_eq!(small.max_connections, 25);
        assert!(small.work_mib >= 4 && small.shm_mib == 64);
        let large = Tuning::for_memory(64 * 1024);
        assert_eq!(large.max_connections, 400);
        assert_eq!(large.maintenance_mib, 2048);
        assert_eq!(large.shared_buffers_mib, 16 * 1024);
    }

    /// Decision 19 and A-H14-6's half here: a direct URL names the slot's login and the
    /// password by reference; the bootstrap closes each database to `PUBLIC`, may run again, and
    /// carries no secret value (the monitor's password is an environment reference).
    #[test]
    fn connections_and_bootstrap_hold_references_only() {
        let engine = engine();
        let cx = test_cx("main");
        let spec = DbSpec::of("postgres");
        let app = RoleSpec {
            database: Some("main".into()),
            ..RoleSpec::of(RoleKind::App)
        };
        let url = engine
            .connection(&spec, &cx, &app, Slot::B, UrlMode::Direct)
            .unwrap();
        assert_eq!(url.scheme, "postgresql");
        assert_eq!(url.user, "main_app_b");
        assert_eq!(url.database.as_deref(), Some("main"));
        assert_eq!(url.password.name, "APP_B");
        assert!(
            engine
                .connection(&spec, &cx, &app, Slot::A, UrlMode::Pooled)
                .is_err()
        );

        let ops = engine.bootstrap_ops(&spec, &cx);
        let texts: Vec<&str> = ops.iter().flat_map(EngineOp::texts).collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("CREATE DATABASE \"main\"") && t.contains("NOT EXISTS")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("REVOKE CONNECT, TEMPORARY ON DATABASE \"main\" FROM PUBLIC")),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("GRANT pg_monitor")),
            "{texts:?}"
        );
        let monitor = ops.last().unwrap();
        assert_eq!(monitor.env_refs()["PW"].name, "MONITOR");
        assert!(
            texts.iter().all(|t| !t.contains("PASSWORD '")),
            "no literal password: {texts:?}"
        );
    }
    /// An op's client reads nothing of `~/.psqlrc`, echoes nothing, stops at the first
    /// error, and its argv never carries a value: the runner's preamble is the only place a value
    /// goes. A `Cli` op that reads a reference waits.
    #[test]
    fn an_ops_client_echoes_nothing_and_its_argv_holds_no_value() {
        let engine = engine();
        let (spec, cx) = (DbSpec::of("postgres"), test_cx("main"));
        let ops = engine.bootstrap_ops(&spec, &cx);
        let with_password = ops
            .iter()
            .find(|op| !op.env_refs().is_empty())
            .expect("the monitoring login's op reads its password");
        let exec = super::op_exec(with_password).unwrap();
        assert_eq!(exec.process, "postgres");
        for flag in ["-X", "-q", "ON_ERROR_STOP=1", "ECHO=none"] {
            assert!(
                exec.argv.iter().any(|a| a == flag),
                "{flag}: {:?}",
                exec.argv
            );
        }
        for echo in ["-a", "-e", "--echo-all", "--echo-queries", "-c", "-f"] {
            assert!(
                !exec.argv.iter().any(|a| a == echo),
                "{echo}: {:?}",
                exec.argv
            );
        }
        let planted = "Planted0Planted0Planted0Planted0Planted0";
        assert!(
            exec.argv
                .iter()
                .all(|a| !a.contains(planted) && !a.contains("PW")),
            "{:?}",
            exec.argv
        );
        assert!(
            exec.script.starts_with("\\getenv pw PW\n"),
            "{}",
            exec.script
        );
        assert!(exec.script.contains(":'pw';\n"), "{}", exec.script);
        assert_eq!(
            exec.preamble.line("PW", planted),
            format!("\\setenv PW {planted}\n")
        );
        let cli = EngineOp::Cli {
            argv: vec!["pg_dump".into()],
            env_refs: with_password.env_refs().clone(),
        };
        assert!(super::op_exec(&cli).is_err());
    }
}
