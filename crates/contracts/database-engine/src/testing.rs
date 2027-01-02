//! The fake engine (tests and offline development; feature `testing`): [`FakeEngine`] is a driver
//! like the real ones, a catalogue (`fake-catalog.toml`), a compiled workload, and ops that are
//! `fake-db …` commands with their passwords as environment references. [`FakeServer`] is a
//! database that runs those commands, so the conformance suite runs in unit CI through
//! [`FakeHarness`], and other crates' tests have an engine whose every op is recorded. The
//! `db-fake` plugin registers [`FakeEngine`] on a platform (spec 035 / H14 decision 1: the second
//! provider of every verb).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use crate::catalog::CatalogError;
use crate::conformance::{Action, Harness};
use crate::{
    Catalog, DatabaseEngine, DbCtx, DbSpec, EngineOp, HealthCheck, OpExec, Preamble, Problem,
    RoleDiff, RoleKind, RoleNames, RoleSpec, RotateStep, Slot, TempLogin, UrlMode, UrlParts,
    resolve,
};
use async_trait::async_trait;
use ever_one_deploy_api::workload::{
    EnvVar, Mount, Port, Probe, ProbeKind, Probes, Process, ResourceLimits, RestartPolicy,
    SecretRef, Workload, WorkloadVolume,
};

/// The fake's catalogue.
pub const CATALOG: &str = include_str!("../fake-catalog.toml");

/// Where the fake keeps its data inside its process.
const DATA_PATH: &str = "/var/lib/fake-db";

/// The fake engine driver.
#[derive(Debug, Clone)]
pub struct FakeEngine {
    catalogs: Vec<Catalog>,
}

impl FakeEngine {
    /// The driver with its catalogue.
    ///
    /// # Errors
    /// The catalogue does not read (a build defect its unit test catches).
    pub fn new() -> Result<Self, CatalogError> {
        Ok(Self {
            catalogs: vec![Catalog::from_toml(CATALOG)?],
        })
    }
}

fn cli(argv: &[&str], password: Option<&SecretRef>) -> EngineOp {
    EngineOp::Cli {
        argv: argv.iter().map(|a| (*a).to_owned()).collect(),
        env_refs: password
            .map(|p| BTreeMap::from([("PW".to_owned(), p.clone())]))
            .unwrap_or_default(),
    }
}

/// The privilege the fake grants a role kind.
const fn privilege(kind: RoleKind) -> &'static str {
    match kind {
        RoleKind::Owner => "owner",
        RoleKind::App | RoleKind::Worker => "write",
        RoleKind::Ro | RoleKind::Custom => "read",
    }
}

impl DatabaseEngine for FakeEngine {
    /// A dump connects as the fake engine's admin (spec 036 / H15).
    fn backup_login(&self, _spec: &DbSpec) -> Option<String> {
        Some("ever_admin".to_owned())
    }

    fn catalogs(&self) -> &[Catalog] {
        &self.catalogs
    }

    fn compile(&self, spec: &DbSpec, cx: &DbCtx) -> Result<Workload, Vec<Problem>> {
        let catalog = self
            .catalog(&spec.engine)
            .ok_or_else(|| vec![Problem::new("/engine", "the fake serves `fake` only")])?;
        let resolved = resolve(spec, catalog, cx.today)?;
        let env = cx
            .credentials
            .admin
            .clone()
            .map(|admin| EnvVar {
                name: "FAKE_DB_ADMIN_PASSWORD".to_owned(),
                value: None,
                secret_ref: Some(admin),
                resource_ref: None,
            })
            .into_iter()
            .collect();
        let probe = Probe {
            kind: ProbeKind::Exec,
            port: None,
            path: None,
            command: self.health_check(spec).argv,
            period_seconds: 10,
            timeout_seconds: 5,
            failure_threshold: 3,
        };
        let process = Process {
            name: "db".to_owned(),
            image: resolved.image,
            command: Vec::new(),
            args: Vec::new(),
            env,
            ports: vec![Port {
                name: "db".to_owned(),
                port: catalog.port,
                protocol: ever_one_deploy_api::workload::Protocol::Tcp,
                expose: ever_one_deploy_api::workload::Exposure::Internal,
            }],
            probes: Probes {
                startup: None,
                liveness: Some(probe.clone()),
                readiness: Some(probe),
            },
            resources: ResourceLimits {
                cpu_millis: resolved.cpu_millis,
                memory_mib: resolved.memory_mib,
                ephemeral_mib: None,
                gpu: None,
            },
            replicas: 1,
            restart: RestartPolicy::Always,
            mounts: vec![Mount::new("data", DATA_PATH)],
            user: None,
            termination_grace_seconds: 30,
            files: Vec::new(),
            autoscale: None,
            runtime: None,
            // Decision 10: never two engines on one volume.
            singleton: true,
            depends_on: Vec::new(),
            metrics: None,
            reach: None,
        };
        Ok(Workload {
            processes: vec![process],
            routes: Vec::new(),
            volumes: vec![WorkloadVolume::named(
                "data",
                None,
                Some(resolved.storage_gib.saturating_mul(1024)),
            )],
            ..Workload::default()
        })
    }

    fn health_check(&self, _spec: &DbSpec) -> HealthCheck {
        HealthCheck {
            argv: vec!["fake-db".to_owned(), "ping".to_owned()],
        }
    }

    fn bootstrap_ops(&self, spec: &DbSpec, cx: &DbCtx) -> Vec<EngineOp> {
        let mut ops = Vec::new();
        for logical in spec.logical(&cx.resource) {
            ops.push(cli(&["fake-db", "database", "create", &logical.name], None));
            ops.push(cli(&["fake-db", "revoke-public", &logical.name], None));
        }
        if let Some(monitor) = &cx.credentials.monitor {
            ops.push(cli(
                &[
                    "fake-db",
                    "group",
                    "create",
                    "ever_monitor_group",
                    "--privilege",
                    "read",
                ],
                None,
            ));
            ops.push(cli(
                &[
                    "fake-db",
                    "login",
                    "create",
                    "ever_monitor",
                    "--group",
                    "ever_monitor_group",
                    "--password-env",
                    "PW",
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
        let mut ops = Vec::new();
        for role in &diff.add {
            let database = role.database.clone().unwrap_or_default();
            let names = RoleNames::of(&database, &role.name);
            let passwords = cx.credentials.role(role).ok_or_else(|| {
                vec![Problem::new(
                    "/roles",
                    format!("no password reference for `{}`", role.name),
                )]
            })?;
            let limit = role.conn_limit().to_string();
            ops.push(cli(
                &[
                    "fake-db",
                    "group",
                    "create",
                    &names.group,
                    "--privilege",
                    privilege(role.kind),
                    "--database",
                    &database,
                    "--limit",
                    &limit,
                ],
                None,
            ));
            ops.push(cli(
                &[
                    "fake-db",
                    "login",
                    "create",
                    &names.login_a,
                    "--group",
                    &names.group,
                    "--password-env",
                    "PW",
                ],
                Some(&passwords.a),
            ));
            ops.push(cli(
                &[
                    "fake-db",
                    "login",
                    "create",
                    &names.login_b,
                    "--group",
                    &names.group,
                    "--disabled",
                ],
                None,
            ));
        }
        for (_, role) in &diff.change {
            let names = RoleNames::of(role.database.as_deref().unwrap_or(""), &role.name);
            let limit = role.conn_limit().to_string();
            ops.push(cli(
                &["fake-db", "group", "limit", &names.group, &limit],
                None,
            ));
        }
        for role in &diff.remove {
            let names = RoleNames::of(role.database.as_deref().unwrap_or(""), &role.name);
            ops.push(cli(&["fake-db", "group", "drop", &names.group], None));
        }
        let _ = spec;
        Ok(ops)
    }

    fn rotate_ops(
        &self,
        _spec: &DbSpec,
        cx: &DbCtx,
        role: &RoleSpec,
        to: Slot,
        step: RotateStep,
    ) -> Result<Vec<EngineOp>, Vec<Problem>> {
        let names = RoleNames::of(role.database.as_deref().unwrap_or(""), &role.name);
        let passwords = cx.credentials.role(role).ok_or_else(|| {
            vec![Problem::new(
                "/roles",
                format!("no password reference for `{}`", role.name),
            )]
        })?;
        Ok(match step {
            RotateStep::WriteInactive => vec![
                cli(
                    &[
                        "fake-db",
                        "login",
                        "set-password",
                        names.login(to),
                        "--password-env",
                        "PW",
                    ],
                    Some(passwords.of(to)),
                ),
                cli(&["fake-db", "login", "enable", names.login(to)], None),
            ],
            RotateStep::DisableOld => vec![cli(
                &["fake-db", "login", "disable", names.login(to.other())],
                None,
            )],
        })
    }

    fn connection(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        role: &RoleSpec,
        slot: Slot,
        mode: UrlMode,
    ) -> Result<UrlParts, Vec<Problem>> {
        if mode != UrlMode::Direct && !spec.pooler {
            return Err(vec![Problem::new(
                "/pooler",
                "the pooler is off: only direct URLs",
            )]);
        }
        let database = role.database.clone().unwrap_or_default();
        let passwords = cx.credentials.role(role).ok_or_else(|| {
            vec![Problem::new(
                "/roles",
                format!("no password reference for `{}`", role.name),
            )]
        })?;
        Ok(UrlParts {
            scheme: "fake".to_owned(),
            user: RoleNames::of(&database, &role.name).login(slot).to_owned(),
            password: passwords.of(slot).clone(),
            host: cx.endpoint.host.clone(),
            port: cx.endpoint.port,
            database: Some(database),
            params: BTreeMap::new(),
        })
    }

    fn temp_login_ops(
        &self,
        _spec: &DbSpec,
        _cx: &DbCtx,
        login: &TempLogin,
    ) -> Result<Vec<EngineOp>, Vec<Problem>> {
        let group = RoleNames::of(
            login.member_of.database.as_deref().unwrap_or(""),
            &login.member_of.name,
        )
        .group;
        let ttl = login.ttl_seconds.to_string();
        Ok(vec![cli(
            &[
                "fake-db",
                "login",
                "create",
                &login.login,
                "--group",
                &group,
                "--password-env",
                "PW",
                "--ttl",
                &ttl,
            ],
            Some(&login.password),
        )])
    }

    fn drop_login_ops(&self, _spec: &DbSpec, _cx: &DbCtx, login: &str) -> Vec<EngineOp> {
        vec![cli(&["fake-db", "login", "drop", login], None)]
    }

    /// The fake target's `exec` runs `cat`, which echoes what it reads, so an op's script (its
    /// texts, one per line) succeeds; a spec that asks for failing ops (`params.fake_ops:
    /// "fail"`) runs `fail` for each op that reads a password, which echoes it all to standard
    /// error, preamble included, and exits 1: what the op runner's redactor must keep out of every
    /// record.
    fn op_exec(&self, spec: &DbSpec, op: &EngineOp) -> Result<OpExec, Vec<Problem>> {
        let fail = spec
            .params
            .get("fake_ops")
            .and_then(serde_json::Value::as_str)
            == Some("fail")
            && !op.env_refs().is_empty();
        let mut script = op.texts().join("\n");
        script.push('\n');
        Ok(OpExec {
            process: "db".to_owned(),
            argv: vec![if fail { "fail" } else { "cat" }.to_owned()],
            script,
            preamble: Preamble::Lines,
        })
    }
}

#[derive(Debug, Clone)]
struct Login {
    password: Option<String>,
    group: String,
    enabled: bool,
    expires_at: Option<u64>,
}

#[derive(Debug, Clone)]
struct Group {
    privilege: String,
    database: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    running: bool,
    databases: BTreeSet<String>,
    groups: BTreeMap<String, Group>,
    logins: BTreeMap<String, Login>,
    clock: u64,
    secrets: BTreeMap<String, String>,
    ran: Vec<EngineOp>,
}

/// A database that runs the fake's ops: logical databases, groups with a privilege, logins with
/// a password, an enabled flag and a TTL, and a clock. Clones share one database.
#[derive(Debug, Clone, Default)]
pub struct FakeServer(Arc<Mutex<State>>);

fn flag<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    argv.iter()
        .position(|a| a == name)
        .and_then(|i| argv.get(i + 1))
        .map(String::as_str)
}

impl FakeServer {
    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Every op run so far, in order.
    #[must_use]
    pub fn ran(&self) -> Vec<EngineOp> {
        self.with(|s| s.ran.clone())
    }

    /// Stores a secret value under a reference's name (the harness's secrets backend).
    pub fn put_secret(&self, reference: &SecretRef, value: &str) {
        self.with(|s| s.secrets.insert(reference.name.clone(), value.to_owned()));
    }

    /// Runs `op`: its references resolved from the stored secrets.
    ///
    /// # Errors
    /// An op the fake does not know, a missing reference, an unknown name.
    pub fn exec(&self, op: &EngineOp) -> Result<String, String> {
        self.with(|s| {
            s.ran.push(op.clone());
            if !s.running {
                return Err("the database is not running".to_owned());
            }
            let EngineOp::Cli { argv, env_refs } = op else {
                return Err("the fake runs commands only".to_owned());
            };
            let env: BTreeMap<&str, String> = env_refs
                .iter()
                .map(|(k, r)| {
                    s.secrets
                        .get(&r.name)
                        .map(|v| (k.as_str(), v.clone()))
                        .ok_or_else(|| format!("no secret `{}`", r.name))
                })
                .collect::<Result<_, _>>()?;
            let words: Vec<&str> = argv.iter().map(String::as_str).collect();
            match words.as_slice() {
                ["fake-db", "ping"] => Ok("pong".to_owned()),
                ["fake-db", "database", "create", name] => {
                    s.databases.insert((*name).to_owned());
                    Ok(String::new())
                }
                ["fake-db", "revoke-public", _] => Ok(String::new()),
                ["fake-db", "group", "create", name, ..] => {
                    let privilege = flag(argv, "--privilege").unwrap_or("read").to_owned();
                    let database = flag(argv, "--database").map(str::to_owned);
                    s.groups.insert(
                        (*name).to_owned(),
                        Group {
                            privilege,
                            database,
                        },
                    );
                    Ok(String::new())
                }
                ["fake-db", "group", "limit", name, _] => s
                    .groups
                    .contains_key(*name)
                    .then(String::new)
                    .ok_or_else(|| format!("no group `{name}`")),
                ["fake-db", "group", "drop", name] => {
                    s.groups.remove(*name);
                    s.logins.retain(|_, l| l.group != *name);
                    Ok(String::new())
                }
                ["fake-db", "login", "create", name, ..] => {
                    let group = flag(argv, "--group").unwrap_or("").to_owned();
                    if !s.groups.contains_key(&group) {
                        return Err(format!("no group `{group}`"));
                    }
                    let disabled = argv.iter().any(|a| a == "--disabled");
                    let expires_at = flag(argv, "--ttl")
                        .and_then(|t| t.parse::<u64>().ok())
                        .map(|ttl| s.clock + ttl);
                    s.logins.insert(
                        (*name).to_owned(),
                        Login {
                            password: if disabled {
                                None
                            } else {
                                env.get("PW").cloned()
                            },
                            group,
                            enabled: !disabled,
                            expires_at,
                        },
                    );
                    Ok(String::new())
                }
                ["fake-db", "login", "set-password", name, ..] => {
                    let password = env.get("PW").cloned();
                    let login = s
                        .logins
                        .get_mut(*name)
                        .ok_or_else(|| format!("no login `{name}`"))?;
                    login.password = password;
                    Ok(String::new())
                }
                ["fake-db", "login", verb @ ("enable" | "disable"), name] => {
                    let login = s
                        .logins
                        .get_mut(*name)
                        .ok_or_else(|| format!("no login `{name}`"))?;
                    login.enabled = *verb == "enable";
                    Ok(String::new())
                }
                ["fake-db", "login", "drop", name] => {
                    s.logins.remove(*name);
                    Ok(String::new())
                }
                other => Err(format!("the fake does not know {other:?}")),
            }
        })
    }

    /// Whether `login` with `password` may do `action` in `database`.
    #[must_use]
    pub fn can(&self, login: &str, password: &str, database: &str, action: Action) -> bool {
        self.with(|s| {
            let Some(l) = s.logins.get(login) else {
                return false;
            };
            let Some(group) = s.groups.get(&l.group) else {
                return false;
            };
            let open = s.running
                && l.enabled
                && l.password.as_deref() == Some(password)
                && l.expires_at.is_none_or(|at| s.clock < at)
                && s.databases.contains(database)
                && group.database.as_deref().is_none_or(|d| d == database);
            open && match action {
                Action::Connect | Action::Select => true,
                Action::Dml => matches!(group.privilege.as_str(), "write" | "owner"),
                Action::Ddl => group.privilege == "owner",
            }
        })
    }
}

/// The conformance harness on the fake: the workload "runs" when it is the catalogue's image.
pub struct FakeHarness {
    engine: Arc<FakeEngine>,
    server: FakeServer,
    cx: DbCtx,
}

impl FakeHarness {
    /// A harness with a fresh fake database, compiled in `cx`.
    ///
    /// # Errors
    /// The catalogue does not read.
    pub fn new(cx: DbCtx) -> Result<Self, CatalogError> {
        Ok(Self {
            engine: Arc::new(FakeEngine::new()?),
            server: FakeServer::default(),
            cx,
        })
    }

    /// The database it runs.
    #[must_use]
    pub const fn server(&self) -> &FakeServer {
        &self.server
    }
}

#[async_trait]
impl Harness for FakeHarness {
    fn engine(&self) -> Arc<dyn DatabaseEngine> {
        self.engine.clone()
    }

    fn spec(&self) -> DbSpec {
        DbSpec::of("fake")
    }

    fn cx(&self) -> DbCtx {
        self.cx.clone()
    }

    async fn put_secret(&self, reference: &SecretRef, value: &str) {
        self.server.put_secret(reference, value);
    }

    async fn start(&self, workload: &Workload, _cx: &DbCtx) -> Result<(), String> {
        let image = workload
            .processes
            .first()
            .map(|p| p.image.repository.clone())
            .ok_or("no process")?;
        if !image.starts_with("fake-db") {
            return Err(format!("the fake runs its own images, not `{image}`"));
        }
        self.server.with(|s| s.running = true);
        Ok(())
    }

    async fn exec(&self, op: &EngineOp) -> Result<String, String> {
        self.server.exec(op)
    }

    async fn can(
        &self,
        login: &str,
        password: &SecretRef,
        database: &str,
        action: Action,
    ) -> Result<bool, String> {
        let value = self
            .server
            .with(|s| s.secrets.get(&password.name).cloned())
            .unwrap_or_default();
        Ok(self.server.can(login, &value, database, action))
    }

    async fn advance(&self, seconds: u64) {
        self.server.with(|s| s.clock += seconds);
    }
}

/// A context for the fake in tests: a platform target, today's date, no credentials yet.
#[must_use]
pub fn test_cx(resource: &str) -> DbCtx {
    DbCtx {
        resource_id: format!("res_{resource}"),
        resource: resource.to_owned(),
        project: "prj_test".to_owned(),
        environment: "env_test".to_owned(),
        family: crate::Family::Node,
        scope: ever_one_licences_api::Scope::Platform,
        credentials: crate::Credentials::default(),
        endpoint: crate::Endpoint {
            host: format!("{resource}.internal"),
            port: 5999,
        },
        today: time::OffsetDateTime::now_utc().date(),
    }
}

#[cfg(test)]
mod tests {
    use crate::{DbSpec, LogicalSpec, resolve};

    use super::{FakeEngine, FakeHarness, test_cx};
    use crate::DatabaseEngine as _;

    // A-H14-1 on the fake: the whole suite.
    crate::database_engine_conformance!(async { FakeHarness::new(test_cx("main")).ok() });

    /// Decisions 4, 5 and 25 through the fake's catalogue: an EOL major still resolves (an
    /// instance made before its end of life keeps running) but a new instance is
    /// refused it naming the open ones, an extension the flavour lacks names the flavour that has
    /// it, an unknown flavour lists the real ones; the defaults resolve (the control).
    #[test]
    fn the_catalogue_refuses_what_it_cannot_give() {
        let engine = FakeEngine::new().unwrap();
        let catalog = engine.catalog("fake").unwrap();
        let today = test_cx("x").today;
        let ok = resolve(&DbSpec::of("fake"), catalog, today).unwrap();
        assert_eq!((ok.major.as_str(), ok.flavour.as_str()), ("2", "standard"));
        assert_eq!(ok.storage_gib, 1);

        let mut old = DbSpec::of("fake");
        old.version = Some("1".into());
        assert_eq!(resolve(&old, catalog, today).unwrap().major, "1");
        let refused = crate::refuse_past_eol(&old, catalog, today).unwrap();
        assert_eq!(refused.pointer, "/version");
        assert!(refused.message.contains("end of life"), "{refused:?}");
        assert!(
            refused.message.contains('2'),
            "names the open majors: {refused:?}"
        );
        assert_eq!(
            crate::refuse_past_eol(&DbSpec::of("fake"), catalog, today),
            None,
            "the default major is open"
        );

        let mut ext = DbSpec::of("fake");
        ext.databases = vec![LogicalSpec {
            name: "shop".into(),
            extensions: vec!["vector".into()],
        }];
        let refused = resolve(&ext, catalog, today).unwrap_err();
        assert_eq!(refused[0].pointer, "/databases/0/extensions/0");
        assert!(
            refused[0].message.contains("flavour `vector` carries it"),
            "{refused:?}"
        );
        ext.flavour = Some("vector".into());
        assert_eq!(resolve(&ext, catalog, today).unwrap().flavour, "vector");

        let mut odd = DbSpec::of("fake");
        odd.flavour = Some("gold".into());
        let refused = resolve(&odd, catalog, today).unwrap_err();
        assert!(refused[0].message.contains("`standard`"), "{refused:?}");
    }

    /// The registry serves the driver by engine id and lists its catalogue.
    #[test]
    fn the_registry_serves_a_driver_by_engine() {
        let drivers = crate::EngineDrivers::new();
        assert!(drivers.get("fake").is_none());
        let fake: std::sync::Arc<dyn crate::DatabaseEngine> =
            std::sync::Arc::new(FakeEngine::new().unwrap());
        drivers.register(&fake);
        assert!(drivers.get("fake").is_some());
        assert_eq!(drivers.catalogs()[0].engine, "fake");
        assert!(drivers.get("postgres").is_none());
    }
}
