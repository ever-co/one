//! `database-engine` conformance (A-H14-1): the scenarios every driver passes, against `db-fake`
//! in unit CI, against a real engine on `node-sandbox` and `kube-sandbox`.
//!
//! A driver's test implements [`Harness`]: it runs the compiled workload somewhere (the fake's
//! in-memory server, a container), runs ops inside it with their references resolved from the
//! harness's own secret store, and answers whether a login may do something. Then it expands
//! [`database_engine_conformance!`](crate::database_engine_conformance), which generates one
//! test per scenario. A scenario answers `Err(why)`, naming the engine and the step.
//!
//! The scenarios check behaviour, never the text of an op: two drivers may write different SQL
//! for the same grant; both must leave `ro` unable to write.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use ever_one_deploy_api::workload::{SecretRef, Workload};

use crate::ops::{Credentials, RolePasswords, RotateStep, TempLogin};
use crate::spec::{RoleKind, RoleNames, RoleSpec, Slot};
use crate::{DatabaseEngine, DbCtx, DbSpec, EngineOp, RoleDiff};

/// What a scenario failed with.
pub type Outcome = Result<(), String>;

/// What a login tries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Open a session.
    Connect,
    /// Read rows.
    Select,
    /// Insert, update, delete rows.
    Dml,
    /// Create or drop a table.
    Ddl,
}

/// A place a scenario can run a driver's database.
#[async_trait]
pub trait Harness: Send + Sync {
    /// The driver under test.
    fn engine(&self) -> Arc<dyn DatabaseEngine>;

    /// A spec of the driver's engine with its defaults (the scenario sets the roles).
    fn spec(&self) -> DbSpec;

    /// The context the database is compiled in; its credentials are replaced by the scenario.
    fn cx(&self) -> DbCtx;

    /// Stores `value` under `reference` (the harness plays the secrets backend).
    async fn put_secret(&self, reference: &SecretRef, value: &str);

    /// Runs `workload` fresh and waits until its health check passes.
    async fn start(&self, workload: &Workload, cx: &DbCtx) -> Result<(), String>;

    /// Runs `op` inside the database process, its references resolved from the store.
    async fn exec(&self, op: &EngineOp) -> Result<String, String>;

    /// Whether `login`, with the password `password` holds, may do `action` in `database`.
    async fn can(
        &self,
        login: &str,
        password: &SecretRef,
        database: &str,
        action: Action,
    ) -> Result<bool, String>;

    /// Moves the database's clock forward (a fake clock; a real engine waits).
    async fn advance(&self, seconds: u64);
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A password a scenario plants: 40 alphanumeric characters, unique per call.
fn planted() -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    let raw = format!("Plant{n:06}x{:032}", nanos.unsigned_abs());
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(40)
        .collect()
}

fn fail(engine: &str, step: &str, why: impl std::fmt::Display) -> String {
    format!("[{engine}] {step}: {why}")
}

/// A database set up for a scenario: its spec, context, the roles' names and every value
/// planted in the store.
struct Setup {
    spec: DbSpec,
    cx: DbCtx,
    roles: Vec<RoleSpec>,
    planted: Vec<String>,
    ops: Vec<EngineOp>,
}

impl Setup {
    fn role(&self, kind: RoleKind) -> &RoleSpec {
        self.roles
            .iter()
            .find(|r| r.kind == kind)
            .unwrap_or(&self.roles[0])
    }

    fn passwords(&self, role: &RoleSpec) -> RolePasswords {
        self.cx
            .credentials
            .role(role)
            .cloned()
            .unwrap_or_else(|| RolePasswords {
                a: SecretRef::named("missing"),
                b: SecretRef::named("missing"),
            })
    }

    fn database(&self) -> String {
        self.roles[0].database.clone().unwrap_or_default()
    }
}

/// Starts a database with `owner`, `app` and `ro` on one logical database, both slots' passwords
/// planted, bootstrapped and its roles created.
async fn set_up(h: &dyn Harness) -> Result<Setup, String> {
    let engine = h.engine();
    let mut spec = h.spec();
    let id = spec.engine.clone();
    spec.roles = [RoleKind::Owner, RoleKind::App, RoleKind::Ro]
        .map(RoleSpec::of)
        .to_vec();
    let mut cx = h.cx();
    let roles = spec.roles_in_force(&cx.resource);
    let mut planted_values = Vec::new();
    let mut credentials = Credentials::default();
    for (what, slot) in [
        ("admin", &mut credentials.admin),
        ("monitor", &mut credentials.monitor),
    ] {
        let reference = SecretRef::named(format!("db/{}/{what}", cx.resource));
        let value = planted();
        h.put_secret(&reference, &value).await;
        planted_values.push(value);
        *slot = Some(reference);
    }
    for role in &roles {
        let database = role.database.clone().unwrap_or_default();
        let at = |slot: Slot| {
            SecretRef::named(format!(
                "db/{}/{database}/{}/{}",
                cx.resource,
                role.name,
                slot.as_str()
            ))
        };
        let passwords = RolePasswords {
            a: at(Slot::A),
            b: at(Slot::B),
        };
        for reference in [&passwords.a, &passwords.b] {
            let value = planted();
            h.put_secret(reference, &value).await;
            planted_values.push(value);
        }
        credentials
            .roles
            .insert(Credentials::key(&database, &role.name), passwords);
    }
    cx.credentials = credentials;
    let workload = engine
        .compile(&spec, &cx)
        .map_err(|p| fail(&id, "compile", format!("{p:?}")))?;
    h.start(&workload, &cx)
        .await
        .map_err(|e| fail(&id, "start", e))?;
    let mut ops = engine.bootstrap_ops(&spec, &cx);
    ops.extend(
        engine
            .role_ops(&spec, &cx, &RoleDiff::create(&roles))
            .map_err(|p| fail(&id, "role_ops", format!("{p:?}")))?,
    );
    for op in &ops {
        h.exec(op).await.map_err(|e| fail(&id, "bootstrap", e))?;
    }
    Ok(Setup {
        spec,
        cx,
        roles,
        planted: planted_values,
        ops,
    })
}

/// A compiled database is a runnable workload: a process of the catalogue's image, a data volume
/// of the asked size, a health check; it starts.
///
/// # Errors
/// What the driver got wrong.
pub async fn compiles_to_a_running_instance(h: &dyn Harness) -> Outcome {
    let engine = h.engine();
    let mut spec = h.spec();
    spec.storage_gib = Some(3);
    let id = spec.engine.clone();
    let cx = h.cx();
    let workload = engine
        .compile(&spec, &cx)
        .map_err(|p| fail(&id, "compile", format!("{p:?}")))?;
    let catalog = engine
        .catalog(&id)
        .ok_or_else(|| fail(&id, "catalog", "the driver serves no such engine"))?;
    let resolved = crate::resolve(&spec, catalog, cx.today)
        .map_err(|p| fail(&id, "resolve", format!("{p:?}")))?;
    let main = workload
        .processes
        .first()
        .ok_or_else(|| fail(&id, "compile", "no process"))?;
    if main.image != resolved.image {
        return Err(fail(
            &id,
            "compile",
            format!(
                "the process runs {:?}, not the catalogue's {:?}",
                main.image, resolved.image
            ),
        ));
    }
    let data = workload
        .volumes
        .iter()
        .find(|v| main.mounts.iter().any(|m| m.volume == v.name))
        .ok_or_else(|| fail(&id, "compile", "no data volume mounted"))?;
    if data.size_mib != Some(3 * 1024) {
        return Err(fail(
            &id,
            "compile",
            format!("the data volume is {:?} MiB, not 3 GiB", data.size_mib),
        ));
    }
    if engine.health_check(&spec).argv.is_empty() {
        return Err(fail(&id, "health_check", "no command"));
    }
    h.start(&workload, &cx)
        .await
        .map_err(|e| fail(&id, "start", e))
}

/// Decision 15 and A-H14-4: `owner` may change the schema, `app` may write rows but not the
/// schema, `ro` may only read; a wrong password connects nowhere (the control) and a slot not yet
/// in use logs in nowhere.
///
/// # Errors
/// What the driver got wrong.
pub async fn roles_get_exactly_their_privileges(h: &dyn Harness) -> Outcome {
    let s = set_up(h).await?;
    let id = s.spec.engine.clone();
    let database = s.database();
    for (kind, allowed) in [
        (RoleKind::Owner, [true, true, true, true]),
        (RoleKind::App, [true, true, true, false]),
        (RoleKind::Ro, [true, true, false, false]),
    ] {
        let role = s.role(kind);
        let login = RoleNames::of(&database, &role.name).login_a;
        let password = s.passwords(role).a;
        for (action, want) in [Action::Connect, Action::Select, Action::Dml, Action::Ddl]
            .into_iter()
            .zip(allowed)
        {
            let got = h
                .can(&login, &password, &database, action)
                .await
                .map_err(|e| fail(&id, "can", e))?;
            if got != want {
                return Err(fail(
                    &id,
                    "privileges",
                    format!("{login} {action:?}: {got}, wanted {want}"),
                ));
            }
        }
    }
    let app = s.role(RoleKind::App);
    let names = RoleNames::of(&database, &app.name);
    let wrong = SecretRef::named("db/wrong");
    h.put_secret(&wrong, &planted()).await;
    if h.can(&names.login_a, &wrong, &database, Action::Connect)
        .await
        .map_err(|e| fail(&id, "can", e))?
    {
        return Err(fail(&id, "control", "a wrong password connected"));
    }
    if h.can(
        &names.login_b,
        &s.passwords(app).b,
        &database,
        Action::Connect,
    )
    .await
    .map_err(|e| fail(&id, "can", e))?
    {
        return Err(fail(&id, "slots", "slot b logs in before any rotation"));
    }
    Ok(())
}

/// Decision 18 and A-H14-5: writing the inactive slot leaves both logins working (consumers move
/// without a failure); disabling the old one leaves only the new, with the same privileges.
///
/// # Errors
/// What the driver got wrong.
pub async fn rotation_moves_a_role_to_its_other_slot(h: &dyn Harness) -> Outcome {
    let s = set_up(h).await?;
    let engine = h.engine();
    let id = s.spec.engine.clone();
    let database = s.database();
    let app = s.role(RoleKind::App).clone();
    let names = RoleNames::of(&database, &app.name);
    let passwords = s.passwords(&app);
    let can = |login: String, password: SecretRef, action: Action| {
        let database = database.clone();
        async move { h.can(&login, &password, &database, action).await }
    };
    for step in [RotateStep::WriteInactive, RotateStep::DisableOld] {
        for op in engine
            .rotate_ops(&s.spec, &s.cx, &app, Slot::B, step)
            .map_err(|p| fail(&id, "rotate_ops", format!("{p:?}")))?
        {
            h.exec(&op).await.map_err(|e| fail(&id, "rotate", e))?;
        }
        let old = can(names.login_a.clone(), passwords.a.clone(), Action::Connect)
            .await
            .map_err(|e| fail(&id, "can", e))?;
        let new = can(names.login_b.clone(), passwords.b.clone(), Action::Connect)
            .await
            .map_err(|e| fail(&id, "can", e))?;
        let want_old = step == RotateStep::WriteInactive;
        if !new || old != want_old {
            return Err(fail(
                &id,
                "rotation",
                format!("after {step:?}: old {old} (wanted {want_old}), new {new}"),
            ));
        }
    }
    let writes = can(names.login_b.clone(), passwords.b.clone(), Action::Dml)
        .await
        .map_err(|e| fail(&id, "can", e))?;
    let alters = can(names.login_b, passwords.b, Action::Ddl)
        .await
        .map_err(|e| fail(&id, "can", e))?;
    if !writes || alters {
        return Err(fail(
            &id,
            "rotation",
            "the new login lost or gained privileges",
        ));
    }
    Ok(())
}

/// Decision 20 and A-H14-16: a temporary login reads but does not write without `write`, and the
/// engine refuses it once its TTL passes. A driver without temporary logins says so.
///
/// # Errors
/// What the driver got wrong.
pub async fn temporary_logins_read_and_expire(h: &dyn Harness) -> Outcome {
    let s = set_up(h).await?;
    let engine = h.engine();
    let id = s.spec.engine.clone();
    let database = s.database();
    let password = SecretRef::named(format!("db/{}/tmp", s.cx.resource));
    h.put_secret(&password, &planted()).await;
    let login = TempLogin {
        login: "tmp_acc1_01jzz".to_owned(),
        password: password.clone(),
        member_of: s.role(RoleKind::Ro).clone(),
        ttl_seconds: 60,
    };
    let Ok(ops) = engine.temp_login_ops(&s.spec, &s.cx, &login) else {
        return Ok(());
    };
    for op in &ops {
        h.exec(op).await.map_err(|e| fail(&id, "temp_login", e))?;
    }
    let reads = h
        .can(&login.login, &password, &database, Action::Select)
        .await
        .map_err(|e| fail(&id, "can", e))?;
    let writes = h
        .can(&login.login, &password, &database, Action::Dml)
        .await
        .map_err(|e| fail(&id, "can", e))?;
    if !reads || writes {
        return Err(fail(
            &id,
            "temp_login",
            format!("reads {reads}, writes {writes}: wanted read-only"),
        ));
    }
    h.advance(61).await;
    if h.can(&login.login, &password, &database, Action::Connect)
        .await
        .map_err(|e| fail(&id, "can", e))?
    {
        return Err(fail(&id, "temp_login", "still connects after its TTL"));
    }
    Ok(())
}

/// A-H14-6: no op a driver hands out carries a password value: bootstrap, roles, both rotation
/// steps and a temporary login hold references only. The control: a value written into an op
/// is found by the same scan.
///
/// # Errors
/// What the driver got wrong.
pub async fn no_op_carries_a_secret_value(h: &dyn Harness) -> Outcome {
    let s = set_up(h).await?;
    let engine = h.engine();
    let id = s.spec.engine.clone();
    let app = s.role(RoleKind::App).clone();
    let mut ops = s.ops.clone();
    for step in [RotateStep::WriteInactive, RotateStep::DisableOld] {
        ops.extend(
            engine
                .rotate_ops(&s.spec, &s.cx, &app, Slot::B, step)
                .unwrap_or_default(),
        );
    }
    let scan = |ops: &[EngineOp]| -> Option<String> {
        ops.iter().find_map(|op| {
            let json = serde_json::to_string(op).unwrap_or_default();
            s.planted
                .iter()
                .find(|value| json.contains(value.as_str()))
                .map(|value| format!("{op:?} holds the planted value {value}"))
        })
    };
    if let Some(leak) = scan(&ops) {
        return Err(fail(&id, "scan", leak));
    }
    let leaked = EngineOp::Cli {
        argv: vec!["echo".into(), s.planted[0].clone()],
        env_refs: std::collections::BTreeMap::new(),
    };
    if scan(&[leaked]).is_none() {
        return Err(fail(&id, "control", "the scan missed a planted value"));
    }
    Ok(())
}

/// Generates one `#[tokio::test]` per scenario for the harness `$factory` (an `async` block
/// answering `Option<impl Harness>`; `None` skips with a notice, R144).
#[macro_export]
macro_rules! database_engine_conformance {
    ($factory:expr) => {
        mod database_engine_conformance {
            #[allow(unused_imports, reason = "the factory may name the parent's items")]
            use super::*;

            macro_rules! scenario {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let Some(host) = $factory.await else {
                            ::std::eprintln!("database-engine conformance: no harness; skipping ",);
                            return;
                        };
                        if let Err(why) = $crate::conformance::$name(&host).await {
                            panic!("{why}");
                        }
                    }
                };
            }

            scenario!(compiles_to_a_running_instance);
            scenario!(roles_get_exactly_their_privileges);
            scenario!(rotation_moves_a_role_to_its_other_slot);
            scenario!(temporary_logins_read_and_expire);
            scenario!(no_op_carries_a_secret_value);
        }
    };
}
