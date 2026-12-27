//! `ever-one-database-engine-api` — what a database engine driver provides (spec 035 / H14
//! decisions 1–2).
//!
//! The `databases` plugin owns the `database` kind and its programs; each engine family is a
//! driver plugin (`db-postgres`, `db-mysql`, `db-valkey`, …) registered in [`EngineDrivers`], and
//! `db-fake` is the second provider of every verb. Neither side depends on the other.
//!
//! **Every verb is a pure function over data**: a driver never opens a connection from One. It
//! answers its [`Catalog`], a workload to run ([`DatabaseEngine::compile`]), and ops
//! ([`EngineOp`]) the platform runs *inside the database process* through the target's `exec`
//! (H03 decision 1), so the same driver works on a node behind NAT and on a cluster that does not
//! expose the database. Credentials travel as references only ([`ops::Credentials`]).
//!
//! [`conformance`] holds the scenarios every driver passes (A-H14-1).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod catalog;
pub mod conformance;
pub mod ops;
pub mod spec;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use ever_one_deploy_api::workload::{ImageRef, Workload};
use ever_one_licences_api::Scope;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::Date;

pub use catalog::{Catalog, CatalogImage, Flavour, Sizes};
pub use ops::{
    Apply, BackupKind, BackupMethod, ConfigPlan, Credentials, Endpoint, EngineOp, HealthCheck,
    MetricProbe, OpExec, OpRole, Preamble, RoleDiff, RolePasswords, RotateStep, TempLogin,
    UpgradePlan, UrlMode, UrlParts,
};
pub use spec::{DbSpec, LogicalSpec, Mode, RoleKind, RoleNames, RoleSpec, Slot};

/// What a driver refuses, with where in the spec (a JSON pointer) and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// The JSON pointer into the spec (`/version`), empty for the whole spec.
    pub pointer: String,
    /// Why, in words that name the fix.
    pub message: String,
}

impl Problem {
    /// A problem at `pointer`.
    #[must_use]
    pub fn new(pointer: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            pointer: pointer.into(),
            message: message.into(),
        }
    }
}

/// A verb this driver does not offer (yet): one problem naming it.
#[must_use]
pub fn unsupported(engine: &str, verb: &str) -> Vec<Problem> {
    vec![Problem::new(
        "",
        format!("the `{engine}` driver does not offer {verb} yet"),
    )]
}

/// What kind of target a database is placed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    /// A server (H05): the workload runs as processes with an H13 volume.
    Node,
    /// An attached or managed cluster (H07): [`DatabaseEngine::render_kubernetes`] where the
    /// driver renders one, else the workload.
    Kubernetes,
}

/// Where and for whom a database is compiled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbCtx {
    /// The resource (`res_…`).
    pub resource_id: String,
    /// Its name (`main`).
    pub resource: String,
    /// The project's id.
    pub project: String,
    /// The environment's id.
    pub environment: String,
    /// The kind of target.
    pub family: Family,
    /// Ever-managed capacity or the workspace's own target (decision 9).
    pub scope: Scope,
    /// Where the credentials live, by reference.
    pub credentials: Credentials,
    /// Where the database answers inside the environment.
    pub endpoint: Endpoint,
    /// Today, for end-of-life checks (a fake clock in tests).
    pub today: Date,
}

/// A spec resolved against its catalogue: what the instance runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The major version.
    pub major: String,
    /// The flavour.
    pub flavour: String,
    /// The image, by digest.
    pub image: ImageRef,
    /// The full version the image is.
    pub version: String,
    /// CPU in thousandths of a core.
    pub cpu_millis: u32,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// Storage in GiB.
    pub storage_gib: u32,
    /// The licence expression of the engine and flavour.
    pub licence: String,
}

/// Resolves `spec` against `catalog` (decisions 4, 5, 25): a version the catalogue has, a listed
/// flavour, extensions the flavour carries (a missing one names the flavour that has it), sizes
/// defaulted. A version past its end of life still resolves: an instance made before then keeps
/// running and releasing on it ("warn, never force", Q-H14-7). Only a new instance is refused
/// one, by [`refuse_past_eol`] where it is created.
///
/// # Errors
/// Every problem, by pointer.
pub fn resolve(spec: &DbSpec, catalog: &Catalog, today: Date) -> Result<Resolved, Vec<Problem>> {
    let mut problems = Vec::new();
    let (flavour, major) = effective_version(spec, catalog);
    match catalog.flavour(&flavour) {
        Some(f) if f.listed => {
            for (i, logical) in spec.databases.iter().enumerate() {
                for (j, ext) in logical.extensions.iter().enumerate() {
                    if !f.extensions.iter().any(|e| e == ext) {
                        let hint = catalog.flavour_with(ext).map_or_else(
                            || "no flavour of this engine carries it".to_owned(),
                            |other| format!("flavour `{}` carries it", other.id),
                        );
                        problems.push(Problem::new(
                            format!("/databases/{i}/extensions/{j}"),
                            format!("flavour `{flavour}` has no extension `{ext}`: {hint}"),
                        ));
                    }
                }
            }
        }
        _ => problems.push(Problem::new(
            "/flavour",
            format!(
                "`{}` has no flavour `{flavour}`; it has {}",
                catalog.engine,
                catalog
                    .flavours
                    .iter()
                    .filter(|f| f.listed)
                    .map(|f| format!("`{}`", f.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
    let image = catalog.image(&flavour, &major);
    if image.is_none() {
        problems.push(Problem::new(
            "/version",
            format!(
                "`{}` {flavour} has no version `{major}`; it has {}",
                catalog.engine,
                catalog.open_majors(&flavour, today).join(", ")
            ),
        ));
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let found = image.ok_or_else(Vec::new)?;
    let image_ref = found.image_ref().ok_or_else(|| {
        vec![Problem::new(
            "/version",
            "the catalogue image is not by digest",
        )]
    })?;
    Ok(Resolved {
        major,
        version: found.version.clone(),
        image: image_ref,
        cpu_millis: spec.cpu_millis.unwrap_or(catalog.defaults.cpu_millis),
        memory_mib: spec.memory_mib.unwrap_or(catalog.defaults.memory_mib),
        storage_gib: spec
            .storage_gib_written()
            .unwrap_or(catalog.defaults.storage_gib),
        licence: catalog.licence_of(&flavour),
        flavour,
    })
}

/// The refusal of a new instance on a major past its end of life on `today` (decision 5,
/// Q-H14-7), naming the majors a new instance may use; `None` when the major is open, or when
/// the catalogue has no such flavour or version ([`resolve`] names those).
#[must_use]
pub fn refuse_past_eol(spec: &DbSpec, catalog: &Catalog, today: Date) -> Option<Problem> {
    let (flavour, major) = effective_version(spec, catalog);
    let found = catalog.image(&flavour, &major)?;
    if found.eol_date().is_some_and(|eol| eol > today) {
        return None;
    }
    Some(Problem::new(
        "/version",
        format!(
            "`{}` {major} reached its end of life on {}: new instances use {}",
            catalog.engine,
            found.eol,
            catalog.open_majors(&flavour, today).join(", ")
        ),
    ))
}

/// The flavour and major `spec` runs on `catalog`: its own, else the catalogue's defaults.
#[must_use]
pub fn effective_version(spec: &DbSpec, catalog: &Catalog) -> (String, String) {
    (
        spec.flavour
            .clone()
            .unwrap_or_else(|| catalog.default_flavour.clone()),
        spec.version
            .clone()
            .unwrap_or_else(|| catalog.default_version.clone()),
    )
}

/// A database engine driver (decision 2). The required verbs are what every database needs to
/// run and be reached; the others default to "not offered", so a driver grows verb by verb and
/// the conformance suite names what it skips.
pub trait DatabaseEngine: Send + Sync {
    /// The catalogues of the engines this driver serves (`db-valkey`: `valkey`, `redis`, …).
    fn catalogs(&self) -> &[Catalog];

    /// The workload that runs `spec` (processes, the data volume, read-only config files,
    /// probes, ports).
    ///
    /// # Errors
    /// What the spec asks that the driver or the catalogue cannot give, by pointer.
    fn compile(&self, spec: &DbSpec, cx: &DbCtx) -> Result<Workload, Vec<Problem>>;

    /// How the database's health is read.
    fn health_check(&self, spec: &DbSpec) -> HealthCheck;

    /// The ops that make a fresh instance ready: the logical databases, `REVOKE CONNECT FROM
    /// PUBLIC`, the monitoring login, the pooler's auth function (decisions 14, 15, 27, 28).
    fn bootstrap_ops(&self, spec: &DbSpec, cx: &DbCtx) -> Vec<EngineOp>;

    /// The ops that apply `diff` to the roles (decisions 15–16): groups and both slots' logins,
    /// limits, timeouts, grants.
    ///
    /// # Errors
    /// A role the engine cannot express.
    fn role_ops(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        diff: &RoleDiff,
    ) -> Result<Vec<EngineOp>, Vec<Problem>>;

    /// One half of a rotation of `role` to slot `to` (decision 18).
    ///
    /// # Errors
    /// A role the database does not hold.
    fn rotate_ops(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        role: &RoleSpec,
        to: Slot,
        step: RotateStep,
    ) -> Result<Vec<EngineOp>, Vec<Problem>>;

    /// How `role` connects through `slot`'s login (decision 19).
    ///
    /// # Errors
    /// A mode the engine does not have (`pooled` without a pooler).
    fn connection(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        role: &RoleSpec,
        slot: Slot,
        mode: UrlMode,
    ) -> Result<UrlParts, Vec<Problem>>;

    /// The catalogue of `engine`, when this driver serves it.
    fn catalog(&self, engine: &str) -> Option<&Catalog> {
        self.catalogs().iter().find(|c| c.engine == engine)
    }

    /// The ops that create `login` (decision 20): a member of its role, refused by the engine
    /// once its TTL passes.
    ///
    /// # Errors
    /// Not offered by default.
    fn temp_login_ops(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        login: &TempLogin,
    ) -> Result<Vec<EngineOp>, Vec<Problem>> {
        let _ = (cx, login);
        Err(unsupported(&spec.engine, "temporary logins"))
    }

    /// The ops that remove `login` before its TTL.
    fn drop_login_ops(&self, spec: &DbSpec, cx: &DbCtx, login: &str) -> Vec<EngineOp> {
        let _ = (spec, cx, login);
        Vec::new()
    }

    /// How `op` runs through the target's `exec`: the process, the client's
    /// argv and the script it reads; the op runner writes the preamble for its `env_refs` first.
    ///
    /// # Errors
    /// An op the driver does not run through `exec` (by default, every one).
    fn op_exec(&self, spec: &DbSpec, op: &EngineOp) -> Result<OpExec, Vec<Problem>> {
        let _ = op;
        Err(unsupported(&spec.engine, "ops through `exec`"))
    }

    /// The operator a cluster must run for [`Self::render_kubernetes`]'s objects (decision 11),
    /// as cluster discovery names it (`cloudnative-pg`); `None` when the driver renders none.
    fn cluster_operator(&self, engine: &str) -> Option<&'static str> {
        let _ = engine;
        None
    }

    /// The Kubernetes objects that run `spec` through an operator (decision 11), when the
    /// driver renders its own; `None` lets the target render the workload.
    ///
    /// # Errors
    /// What the cluster render cannot express.
    fn render_kubernetes(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
    ) -> Result<Option<Vec<Value>>, Vec<Problem>> {
        let _ = (spec, cx);
        Ok(None)
    }

    /// The plan that applies `changed` parameters (decision 24).
    ///
    /// # Errors
    /// A parameter refused by the engine's schema; not offered by default.
    fn config_plan(
        &self,
        spec: &DbSpec,
        changed: &BTreeMap<String, Value>,
    ) -> Result<ConfigPlan, Vec<Problem>> {
        let _ = changed;
        Err(unsupported(&spec.engine, "parameters"))
    }

    /// The ops that enable and disable extensions in `database` (decision 25).
    ///
    /// # Errors
    /// An extension the flavour does not carry; not offered by default.
    fn extension_ops(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        database: &str,
        enable: &[String],
        disable: &[String],
    ) -> Result<Vec<EngineOp>, Vec<Problem>> {
        let _ = (cx, database, enable, disable);
        Err(unsupported(&spec.engine, "extensions"))
    }

    /// The ops that reload the engine's certificate (decision 23).
    fn tls_ops(&self, spec: &DbSpec, cx: &DbCtx) -> Vec<EngineOp> {
        let _ = (spec, cx);
        Vec::new()
    }

    /// The read-only probe that yields H16's series (decision 28).
    fn metric_probe(&self, spec: &DbSpec, cx: &DbCtx) -> Option<MetricProbe> {
        let _ = (spec, cx);
        None
    }

    /// The login a dump connects as (spec 036 / H15): the engine's admin, whose
    /// password the platform holds. `None`: the engine is not dumped by a system run.
    fn backup_login(&self, spec: &DbSpec) -> Option<String> {
        let _ = spec;
        None
    }

    /// The backup methods H15 runs (plan §2).
    fn backup_methods(&self, spec: &DbSpec, cx: &DbCtx) -> Vec<BackupMethod> {
        let _ = (spec, cx);
        Vec::new()
    }

    /// The plan of an upgrade to major `to` (decision 33).
    ///
    /// # Errors
    /// An upgrade the engine cannot make; not offered by default.
    fn upgrade_plan(
        &self,
        spec: &DbSpec,
        cx: &DbCtx,
        to: &str,
    ) -> Result<UpgradePlan, Vec<Problem>> {
        let _ = (cx, to);
        Err(unsupported(&spec.engine, "upgrades"))
    }

    /// The ops that turn the database read-only (`on`) or writable again (decision 29).
    fn disk_guard_ops(&self, spec: &DbSpec, cx: &DbCtx, on: bool) -> Vec<EngineOp> {
        let _ = (spec, cx, on);
        Vec::new()
    }
}

/// The drivers by engine id. Each driver registers once and serves every engine of its
/// catalogues; a second driver for the same engine replaces the first (the last registered wins,
/// so a test may stand a fake in for a real driver).
///
/// Every registration is also kept in one process-wide registry ([`EngineDrivers::process`]):
/// a resource kind's compile is a plain function with no platform at hand, and drivers are pure
/// functions over data (decision 2), so the `database` kind compiles through that one.
#[derive(Clone, Default)]
pub struct EngineDrivers {
    inner: Arc<RwLock<BTreeMap<String, Arc<dyn DatabaseEngine>>>>,
}

impl std::fmt::Debug for EngineDrivers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineDrivers").finish_non_exhaustive()
    }
}

impl EngineDrivers {
    /// No drivers.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every driver any platform of this process registered.
    #[must_use]
    pub fn process() -> &'static Self {
        static PROCESS: std::sync::OnceLock<EngineDrivers> = std::sync::OnceLock::new();
        PROCESS.get_or_init(Self::new)
    }

    /// Registers `driver` for each engine it serves, here and in [`EngineDrivers::process`].
    pub fn register(&self, driver: &Arc<dyn DatabaseEngine>) {
        self.insert(driver);
        let process = Self::process();
        if !Arc::ptr_eq(&process.inner, &self.inner) {
            process.insert(driver);
        }
    }

    fn insert(&self, driver: &Arc<dyn DatabaseEngine>) {
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        for catalog in driver.catalogs() {
            map.insert(catalog.engine.clone(), Arc::clone(driver));
        }
    }

    /// The driver of `engine`.
    #[must_use]
    pub fn get(&self, engine: &str) -> Option<Arc<dyn DatabaseEngine>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(engine)
            .cloned()
    }

    /// Every engine's catalogue, by engine id.
    #[must_use]
    pub fn catalogs(&self) -> Vec<Catalog> {
        let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        map.iter()
            .filter_map(|(engine, driver)| driver.catalog(engine).cloned())
            .collect()
    }
}
