//! A database's credentials (spec 035 / H14 decision 17).
//!
//! Every password is 40 alphanumeric characters (nothing to URL-encode), made here and written to
//! the default secrets backend at the database's own slot, `db_<project id>.<environment>.<resource>`,
//! under the environment `_`:
//! - `ADMIN`, the platform's superuser, and `MONITOR`, the monitoring login (decision 28);
//! - per role, `<DATABASE>_<ROLE>_A` (slot `a`'s login), and `<DATABASE>_<ROLE>_PASSWORD` and
//!   `<DATABASE>_<ROLE>_URL`, the role's current password and URL, which rotation writes anew
//!   together with slot `b`'s `<DATABASE>_<ROLE>_B`.
//!
//! A database in `attach` mode keeps them in the installation's `openbao` backend instead: the
//! fleet's shared cluster reads its roles' passwords from that store, through
//! `ExternalSecret`s that name the same entries ([`backend_of`]).
//!
//! The kind's compile and its outputs name these addresses ([`Place`]), never a value: both are
//! plain functions of what a compile is given (workspace, project, environment and resource
//! name), and a resource is never renamed. The [`Maker`] consumer writes the values a database
//! lacks after each change of it; a value that exists is never replaced. When a database is
//! purged, its slot's values are erased, versions included, unless a live database of the same
//! name holds the slot by then.

use std::collections::BTreeSet;

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_database_engine_api::{DbSpec, Mode, RoleSpec, Slot, UrlMode};
use ever_one_deploy_api::workload::{SecretAddress, SecretPiece, SecretRef};
use ever_one_plugin_api::EventConsumer;
use ever_one_resources_api::ResourceSpecs;
use ever_one_resources_api::slots::ResourceCatalog;
use ever_one_secrets_api::{
    DEFAULT_BACKEND, SLOT_ENVIRONMENT, SecretTarget, SecretValue, SecretsBackend, SecretsBackends,
};
use ring::rand::{SecureRandom as _, SystemRandom};
use serde_json::Value;

/// How a database's credential slot starts.
pub const SLOT_PREFIX: &str = "db_";

/// A password's length (decision 17).
pub const PASSWORD_LEN: usize = 40;

/// The platform superuser's password.
pub const ADMIN: &str = "ADMIN";

/// The monitoring login's password.
pub const MONITOR: &str = "MONITOR";

/// A name part as a secret name takes it: upper case, every character that is not a letter or a
/// digit turned to `_`.
#[must_use]
pub fn upper(part: &str) -> String {
    part.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// The names of one role's values in the slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleValues {
    /// Slot `a`'s password.
    pub a: String,
    /// Slot `b`'s password (written by rotation).
    pub b: String,
    /// The current password.
    pub password: String,
    /// The current URL.
    pub url: String,
}

impl RoleValues {
    /// The values of `role` in logical database `database`.
    #[must_use]
    pub fn of(database: &str, role: &str) -> Self {
        let base = format!("{}_{}", upper(database), upper(role));
        Self {
            a: format!("{base}_A"),
            b: format!("{base}_B"),
            password: format!("{base}_PASSWORD"),
            url: format!("{base}_URL"),
        }
    }

    /// The password of `slot`.
    #[must_use]
    pub fn slot(&self, slot: Slot) -> &str {
        match slot {
            Slot::A => &self.a,
            Slot::B => &self.b,
        }
    }
}

/// Where one database's credentials live.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project's id.
    pub project: &'a str,
    /// The environment's name.
    pub environment: &'a str,
    /// The resource's name.
    pub resource: &'a str,
    /// The namespace it answers in when it is placed on a cluster; `None` elsewhere.
    pub cluster_namespace: Option<&'a str>,
    /// The secrets backend that holds them ([`backend_of`]).
    pub backend: &'static str,
}

/// The secrets backend a database's credentials live in: the default one, or `openbao` for a
/// database in `attach` mode, whose roles' passwords the fleet's store reads.
#[must_use]
pub fn backend_of(spec: &DbSpec) -> &'static str {
    if spec.mode == Mode::Attach {
        ever_one_secrets_api::ids::OPENBAO
    } else {
        DEFAULT_BACKEND
    }
}

impl Place<'_> {
    /// The slot: `db_<project id>.<environment>.<resource>`.
    #[must_use]
    pub fn slot(&self) -> String {
        format!(
            "{SLOT_PREFIX}{}.{}.{}",
            self.project, self.environment, self.resource
        )
    }

    /// The backend's target for the slot.
    #[must_use]
    pub fn target(&self) -> SecretTarget {
        SecretTarget {
            workspace: self.workspace,
            project: None,
            actor: None,
            slot: Some(self.slot()),
        }
    }

    /// Where the value `name` lives (its current version).
    #[must_use]
    pub fn address(&self, name: &str) -> SecretAddress {
        SecretAddress {
            backend: self.backend.to_owned(),
            address: self.target().address(SLOT_ENVIRONMENT, name),
            version: None,
        }
    }

    /// A reference named `label`, pinned to the value `name`: a node fetches it by address.
    #[must_use]
    pub fn pinned(&self, label: impl Into<String>, name: &str) -> SecretRef {
        SecretRef {
            name: label.into(),
            pinned: vec![SecretPiece::Secret(self.address(name))],
        }
    }
}

const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// A fresh password: [`PASSWORD_LEN`] characters drawn uniformly from letters and digits
/// (rejection sampling, so no modulo bias).
///
/// # Errors
/// The system random source failed.
pub fn password() -> Result<SecretValue, OneError> {
    // The largest multiple of the alphabet a byte holds: bytes at or above it are drawn again.
    let limit = 256 - (256 % ALNUM.len());
    let rng = SystemRandom::new();
    let mut out = String::with_capacity(PASSWORD_LEN);
    while out.len() < PASSWORD_LEN {
        let mut bytes = [0_u8; 64];
        rng.fill(&mut bytes)
            .map_err(|_| OneError::internal("the system random source failed"))?;
        for b in bytes.map(usize::from) {
            if b < limit {
                out.push(char::from(ALNUM[b % ALNUM.len()]));
                if out.len() == PASSWORD_LEN {
                    break;
                }
            }
        }
    }
    Ok(SecretValue::new(out))
}

fn backend_error(e: impl std::fmt::Display) -> OneError {
    OneError::internal(format!("databases: the secrets backend: {e}"))
}

/// A role's URL with `password` written in, when its engine's driver is installed.
fn url_of(
    spec: &DbSpec,
    place: Place<'_>,
    role: &RoleSpec,
    password: &SecretValue,
) -> Option<SecretValue> {
    let driver = crate::drivers().get(&spec.engine)?;
    let cx = crate::kind::context(spec, place);
    let parts = driver
        .connection(spec, &cx, role, Slot::A, UrlMode::Direct)
        .ok()?;
    Some(SecretValue::new(parts.render(password.expose())))
}

/// Writes the credentials `spec` needs at `place` that the backend lacks; answers how many it
/// wrote. A role's `_A` is written before the `_PASSWORD` and `_URL` made from it, and those are
/// made from what is stored, so a run stopped halfway is finished by the next one. A URL waits
/// for its engine's driver (the next change of the database writes it).
///
/// # Errors
/// The backend's, or the random source's.
pub async fn ensure(
    backend: &dyn SecretsBackend,
    place: Place<'_>,
    spec: &DbSpec,
) -> Result<usize, OneError> {
    let target = place.target();
    let have: BTreeSet<String> = backend
        .list(&target, Some(SLOT_ENVIRONMENT))
        .await
        .map_err(backend_error)?
        .into_iter()
        .map(|m| m.name)
        .collect();
    // The endpoint the URLs name (once the engine's driver is installed).
    let endpoint = crate::drivers().get(&spec.engine).map(|_| {
        let cx = crate::kind::context(spec, place);
        format!("{}:{}", cx.endpoint.host, cx.endpoint.port)
    });
    let mut made = 0;
    for name in [ADMIN, MONITOR] {
        if !have.contains(name) {
            put(backend, &target, name, &password()?).await?;
            made += 1;
        }
    }
    for role in spec.roles_in_force(place.resource) {
        let database = role.database.clone().unwrap_or_default();
        let names = RoleValues::of(&database, &role.name);
        let fresh = if have.contains(&names.a) {
            None
        } else {
            let value = password()?;
            put(backend, &target, &names.a, &value).await?;
            made += 1;
            Some(value)
        };
        if have.contains(&names.password) && have.contains(&names.url) {
            // A URL made for another endpoint (a placement that moved the database) is
            // rewritten to name this one; its login and password stay.
            if let Some(endpoint) = &endpoint {
                let stored = read(backend, &target, &names.url).await?;
                if let Some(url) = moved(stored.expose(), endpoint) {
                    put(backend, &target, &names.url, &SecretValue::new(url)).await?;
                    made += 1;
                }
            }
            continue;
        }
        let current = match (fresh, have.contains(&names.password)) {
            (Some(value), false) => value,
            (_, true) => read(backend, &target, &names.password).await?,
            (None, false) => read(backend, &target, &names.a).await?,
        };
        if !have.contains(&names.password) {
            put(backend, &target, &names.password, &current).await?;
            made += 1;
        }
        if !have.contains(&names.url)
            && let Some(url) = url_of(spec, place, &role, &current)
        {
            put(backend, &target, &names.url, &url).await?;
            made += 1;
        }
    }
    Ok(made)
}

/// `url` (`scheme://user:password@host:port[/database][?params]`) naming `endpoint` instead of
/// its own `host:port`; `None` when it already names `endpoint` or names none. Only the authority
/// is read (a login and a password are alphanumeric), so an `@` in a parameter is left alone.
fn moved(url: &str, endpoint: &str) -> Option<String> {
    let start = url.find("://")? + 3;
    let end = url[start..]
        .find(['/', '?'])
        .map_or(url.len(), |i| start + i);
    let at = start + url[start..end].rfind('@')? + 1;
    (url[at..end] != *endpoint).then(|| format!("{}{endpoint}{}", &url[..at], &url[end..]))
}

async fn put(
    backend: &dyn SecretsBackend,
    target: &SecretTarget,
    name: &str,
    value: &SecretValue,
) -> Result<(), OneError> {
    backend
        .set(target, SLOT_ENVIRONMENT, name, value)
        .await
        .map_err(backend_error)
}

async fn read(
    backend: &dyn SecretsBackend,
    target: &SecretTarget,
    name: &str,
) -> Result<SecretValue, OneError> {
    backend
        .resolve(target, SLOT_ENVIRONMENT, &[name.to_owned()])
        .await
        .map_err(backend_error)?
        .remove(name)
        .ok_or_else(|| {
            OneError::internal(format!("databases: `{name}` is listed but has no value"))
        })
}

/// Consumer `databases.credentials`: after a database is created, changed, cloned or
/// restored, the credentials it lacks are made.
pub(crate) struct Maker {
    pub(crate) specs: ResourceSpecs,
    pub(crate) catalog: ResourceCatalog,
    pub(crate) backends: SecretsBackends,
    /// Where a database answers on a cluster.
    pub(crate) namespaces: ever_one_resources_api::ClusterNamespaces,
}

impl Maker {
    /// A purged database's credentials are erased, every version, unless a live resource of
    /// its name in its environment holds the slot (a database made again under the same name).
    /// The event names the environment by id; a gone environment leaves the slot as it is.
    async fn erase_purged(&self, workspace: WorkspaceId, data: &Value) -> Result<(), OneError> {
        let field = |name: &str| data.get(name).and_then(Value::as_str);
        let (Some(project), Some(environment_id), Some(name)) =
            (field("project_id"), field("environment_id"), field("name"))
        else {
            return Ok(());
        };
        let environment = match self.catalog.environment(workspace, environment_id).await {
            Ok(Some(e)) => e,
            Ok(None) | Err(OneError::NotConfigured(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        if self
            .catalog
            .resource_named(workspace, environment_id, name)
            .await?
            .is_some()
        {
            return Ok(());
        }
        // The event does not say the mode it had: each backend that may hold the slot.
        for id in [DEFAULT_BACKEND, ever_one_secrets_api::ids::OPENBAO] {
            let Some(backend) = self.backends.get(id) else {
                continue;
            };
            let place = Place {
                workspace,
                project,
                environment: &environment.name,
                resource: name,
                cluster_namespace: None,
                backend: id,
            };
            let target = place.target();
            let stored = backend
                .list(&target, Some(SLOT_ENVIRONMENT))
                .await
                .map_err(backend_error)?;
            for meta in &stored {
                backend
                    .erase(&target, SLOT_ENVIRONMENT, &meta.name)
                    .await
                    .map_err(backend_error)?;
            }
            if !stored.is_empty() {
                tracing::info!(project, environment = %environment.name, name, erased = stored.len(),
                    backend = id, "databases: a purged database's credentials erased");
            }
        }
        Ok(())
    }
}

#[async_trait]
impl EventConsumer for Maker {
    fn name(&self) -> &'static str {
        "databases.credentials"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(
            event_type,
            "resource.created"
                | "resource.updated"
                | "resource.moved"
                | "resource.cloned"
                | "resource.restored"
                | "resource.purged"
        )
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        if event.data.get("kind").and_then(Value::as_str) != Some(crate::kind::DATABASE.id) {
            return Ok(());
        }
        let Some(id) = event.data.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(workspace) = event
            .topic
            .strip_prefix("resources:")
            .and_then(|w| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        if event.event_type == "resource.purged" {
            return self.erase_purged(workspace, &event.data).await;
        }
        // The resource as it is now, not as the event saw it (the outbox's rule for state).
        let snapshot = match self.specs.get(id).await {
            Ok(Some(s)) => s,
            Ok(None) | Err(OneError::NotConfigured(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        if snapshot.deleted
            || snapshot.kind != crate::kind::DATABASE.id
            || snapshot.workspace != workspace
        {
            return Ok(());
        }
        // A spec that does not read is the kind's schema's to refuse; it has no credentials.
        let Ok(spec) = serde_json::from_value::<DbSpec>(snapshot.spec.clone()) else {
            return Ok(());
        };
        let id = backend_of(&spec);
        let Some(backend) = self.backends.get(id) else {
            tracing::warn!(resource = %snapshot.id, backend = id,
                "databases: no such secrets backend here; the credentials wait");
            return Ok(());
        };
        // Where it answers on a cluster, which its URLs name. A target that cannot say (a
        // cluster with several prepared namespaces, where nothing runs yet) leaves them waiting.
        let namespace = match self.namespaces.of(workspace, &snapshot.id).await {
            Ok(namespace) => namespace,
            Err(OneError::Invalid(why)) => {
                tracing::warn!(resource = %snapshot.id, %why,
                    "databases: where the database answers is unknown; the credentials wait");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let place = Place {
            workspace,
            project: &snapshot.project_id,
            environment: &snapshot.environment,
            resource: &snapshot.name,
            cluster_namespace: namespace.as_deref(),
            backend: id,
        };
        let made = ensure(backend.as_ref(), place, &spec).await?;
        if made > 0 {
            tracing::info!(resource = %snapshot.id, made, "databases: credentials written");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use ever_one_core::WorkspaceId;
    use ever_one_database_engine_api::DbSpec;
    use ever_one_secrets_api::{
        DEFAULT_BACKEND, SLOT_ENVIRONMENT, SecretMeta, SecretTarget, SecretValue, SecretsBackend,
        SecretsError, ids::OPENBAO,
    };
    use serde_json::json;

    use super::{
        ADMIN, MONITOR, PASSWORD_LEN, Place, RoleValues, backend_of, ensure, moved, password, upper,
    };

    /// The backend's values by `<scope key>/<environment>/<name>`.
    #[derive(Default)]
    struct Memory(Mutex<BTreeMap<String, String>>);

    impl Memory {
        fn key(target: &SecretTarget, environment: &str, name: &str) -> String {
            target.address(environment, name)
        }

        fn value(&self, place: Place<'_>, name: &str) -> Option<String> {
            self.0
                .lock()
                .unwrap()
                .get(&Self::key(&place.target(), SLOT_ENVIRONMENT, name))
                .cloned()
        }
    }

    #[async_trait]
    impl SecretsBackend for Memory {
        fn id(&self) -> &'static str {
            "ever"
        }
        fn readable(&self) -> bool {
            true
        }
        async fn list(
            &self,
            target: &SecretTarget,
            environment: Option<&str>,
        ) -> Result<Vec<SecretMeta>, SecretsError> {
            let prefix = format!(
                "{}/{}/",
                target.scope_key(),
                environment.unwrap_or_default()
            );
            Ok(self
                .0
                .lock()
                .unwrap()
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .map(|name| SecretMeta {
                    name: name.to_owned(),
                    environment: SLOT_ENVIRONMENT.to_owned(),
                    readable: true,
                    updated_at: None,
                })
                .collect())
        }
        async fn set(
            &self,
            target: &SecretTarget,
            environment: &str,
            name: &str,
            value: &SecretValue,
        ) -> Result<(), SecretsError> {
            self.0.lock().unwrap().insert(
                Self::key(target, environment, name),
                value.expose().to_owned(),
            );
            Ok(())
        }
        async fn delete(
            &self,
            target: &SecretTarget,
            environment: &str,
            name: &str,
        ) -> Result<bool, SecretsError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .remove(&Self::key(target, environment, name))
                .is_some())
        }
        async fn resolve(
            &self,
            target: &SecretTarget,
            environment: &str,
            names: &[String],
        ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
            let map = self.0.lock().unwrap();
            Ok(names
                .iter()
                .filter_map(|n| {
                    map.get(&Self::key(target, environment, n))
                        .map(|v| (n.clone(), SecretValue::new(v.clone())))
                })
                .collect())
        }
    }

    fn place(workspace: WorkspaceId) -> Place<'static> {
        Place {
            workspace,
            project: "prj_01",
            environment: "production",
            resource: "main-db",
            cluster_namespace: None,
            backend: DEFAULT_BACKEND,
        }
    }

    /// An attached database's credentials live in the `openbao` backend, which the
    /// fleet's store reads; every other database's in the default one.
    #[test]
    fn an_attached_databases_credentials_live_in_openbao() {
        let attach: DbSpec = serde_json::from_value(
            json!({ "engine": "postgres", "mode": "attach", "attach_cluster": "pg" }),
        )
        .unwrap();
        let mut at = place(WorkspaceId::new());
        at.backend = backend_of(&attach);
        assert_eq!(at.address("app").backend, OPENBAO);
        // The control: a database One runs keeps the default backend.
        let own: DbSpec = serde_json::from_value(json!({ "engine": "postgres" })).unwrap();
        assert_eq!(backend_of(&own), DEFAULT_BACKEND);
        assert_ne!(DEFAULT_BACKEND, OPENBAO);
    }

    /// Decision 17: 40 letters and digits, a new one each time.
    #[test]
    fn a_password_is_forty_letters_and_digits() {
        let a = password().unwrap();
        let b = password().unwrap();
        assert_eq!(a.expose().len(), PASSWORD_LEN);
        assert!(
            a.expose().bytes().all(|c| c.is_ascii_alphanumeric()),
            "{a:?}"
        );
        assert_ne!(a.expose(), b.expose());
    }

    /// One slot per database, every value under `_`, names upper case per role.
    #[test]
    fn a_database_has_a_slot_of_its_own() {
        let workspace = WorkspaceId::new();
        let p = place(workspace);
        assert_eq!(p.slot(), "db_prj_01.production.main-db");
        assert_eq!(
            p.address(ADMIN).address,
            format!("{workspace}/db_prj_01.production.main-db/_/ADMIN")
        );
        assert_eq!(p.address(ADMIN).backend, "ever");
        assert_eq!(upper("main-db"), "MAIN_DB");
        let names = RoleValues::of("main_db", "app");
        assert_eq!(
            [names.a, names.b, names.password, names.url],
            [
                "MAIN_DB_APP_A",
                "MAIN_DB_APP_B",
                "MAIN_DB_APP_PASSWORD",
                "MAIN_DB_APP_URL"
            ]
        );
        let pinned = p.pinned("DB_MAIN_DB_ADMIN", ADMIN);
        assert_eq!(pinned.name, "DB_MAIN_DB_ADMIN");
        assert_eq!(pinned.pinned.len(), 1);
    }

    /// The credentials consumer over the fake engine: a database gets its admin, monitor and
    /// per-role passwords, each role's current password is slot `a`'s, its URL carries it, and
    /// nothing is made twice: a second run writes nothing, a value removed is made again from what
    /// is stored, and a role added later gets its own.
    #[tokio::test]
    async fn the_credentials_a_database_lacks_are_made_once() {
        let fake: std::sync::Arc<dyn ever_one_database_engine_api::DatabaseEngine> =
            std::sync::Arc::new(ever_one_database_engine_api::testing::FakeEngine::new().unwrap());
        crate::drivers().register(&fake);
        let backend = Memory::default();
        let p = place(WorkspaceId::new());
        let spec: DbSpec = serde_json::from_value(json!({ "engine": "fake" })).unwrap();
        let made = ensure(&backend, p, &spec).await.unwrap();
        assert_eq!(
            made, 8,
            "ADMIN, MONITOR, and owner and app with _A, _PASSWORD, _URL"
        );
        let app = RoleValues::of("main_db", "app");
        let a = backend.value(p, &app.a).unwrap();
        assert_eq!(a.len(), PASSWORD_LEN);
        assert_eq!(backend.value(p, &app.password).unwrap(), a);
        assert!(backend.value(p, ADMIN).is_some() && backend.value(p, MONITOR).is_some());
        assert_ne!(backend.value(p, ADMIN), backend.value(p, MONITOR));
        assert!(
            backend.value(p, &app.b).is_none(),
            "slot b waits for rotation"
        );
        let url = backend.value(p, &app.url).unwrap();
        assert!(url.contains(&a), "the URL carries the current password");
        assert!(url.contains("main_db_app_a"), "slot a's login");

        assert_eq!(ensure(&backend, p, &spec).await.unwrap(), 0, "made once");

        backend
            .0
            .lock()
            .unwrap()
            .retain(|k, _| !k.ends_with("/_/MAIN_DB_APP_PASSWORD"));
        assert_eq!(ensure(&backend, p, &spec).await.unwrap(), 1);
        assert_eq!(
            backend.value(p, &app.password).unwrap(),
            a,
            "made again from slot a"
        );

        let more: DbSpec = serde_json::from_value(json!({ "engine": "fake",
            "roles": [{ "name": "app", "kind": "app" }, { "name": "reports", "kind": "ro" }] }))
        .unwrap();
        assert!(ensure(&backend, p, &more).await.unwrap() >= 2);
        assert_eq!(backend.value(p, &app.a).unwrap(), a, "never replaced");
        assert!(
            backend
                .value(p, &RoleValues::of("main_db", "reports").a)
                .is_some()
        );
    }

    /// A database on a cluster names the operator's Service in its URLs, and one moved
    /// there gets each URL rewritten to name it, its login and password kept, once.
    #[tokio::test]
    async fn a_url_names_where_the_database_answers() {
        let fake: std::sync::Arc<dyn ever_one_database_engine_api::DatabaseEngine> =
            std::sync::Arc::new(ever_one_database_engine_api::testing::FakeEngine::new().unwrap());
        crate::drivers().register(&fake);
        let backend = Memory::default();
        let node = place(WorkspaceId::new());
        let spec: DbSpec = serde_json::from_value(json!({ "engine": "fake" })).unwrap();
        ensure(&backend, node, &spec).await.unwrap();
        let app = RoleValues::of("main_db", "app");
        let before = backend.value(node, &app.url).unwrap();
        assert!(before.contains("@main-db.production.internal:"), "{before}");

        let cluster = Place {
            cluster_namespace: Some("ever-prj-01-production"),
            ..node
        };
        assert_eq!(
            ensure(&backend, cluster, &spec).await.unwrap(),
            2,
            "the owner's URL and the app's"
        );
        assert_eq!(
            backend.value(cluster, &app.url).unwrap(),
            before.replace(
                "main-db.production.internal",
                "main-db-rw.ever-prj-01-production.svc"
            )
        );
        assert_eq!(ensure(&backend, cluster, &spec).await.unwrap(), 0);
    }

    /// Only the endpoint of a URL changes.
    #[test]
    fn a_moved_url_keeps_all_but_its_endpoint() {
        assert_eq!(
            moved("postgres://u:p@a:5432/db?sslmode=require", "b:5432").as_deref(),
            Some("postgres://u:p@b:5432/db?sslmode=require")
        );
        assert_eq!(
            moved("postgres://u:p@a:5432", "b:6432").as_deref(),
            Some("postgres://u:p@b:6432")
        );
        assert_eq!(
            moved("postgres://u:p@a:5432/db?application_name=x@y", "b:5432").as_deref(),
            Some("postgres://u:p@b:5432/db?application_name=x@y"),
            "an `@` past the authority is not the login's"
        );
        assert_eq!(moved("postgres://u:p@a:5432/db", "a:5432"), None);
        assert_eq!(moved("not a url", "b:5432"), None);
        assert_eq!(moved("postgres://a:5432/db?x=u@v", "b:5432"), None);
    }
}
