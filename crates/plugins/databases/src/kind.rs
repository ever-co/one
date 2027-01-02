//! The `database` resource kind (spec 035 / H14 decision 1, H01 decision 1).
//!
//! It replaces the `resources` plugin's provisional registration (which stored a spec and
//! compiled nothing) and compiles a database through its engine's driver: the driver is looked up
//! in [`crate::drivers`] by the spec's `engine`, so the kind knows no engine itself.
//!
//! The credentials a compiled workload names are references pinned to where their values live
//! ([`crate::credentials::Place`]): the `databases.credentials` consumer writes the
//! values; a release never holds one (A-H14-6). The outputs (decision 19) are the same
//! addresses, and the plain parts of the default role's connection.

use std::collections::BTreeMap;

use ever_one_database_engine_api::{
    Credentials, DbCtx, DbSpec, Endpoint, Family, Mode, RoleNames, RolePasswords, Slot,
};
use ever_one_deploy_api::workload::{InternalHost, Workload};
use ever_one_licences_api::Scope;
use ever_one_resources_api::kinds::{
    CompileError, EnvCtx, KindRegistration, OutputDecl, OutputValue, Resolver, Spec,
};
use ever_one_resources_api::schema::Problem;

use crate::credentials::{ADMIN, MONITOR, Place, RoleValues};

/// The kind's spec schema.
pub const SCHEMA: &str = include_str!("../schema/database.schema.json");

/// The roles whose URL is an output of its own (`<role>_url`, decision 19), when the first logical
/// database has one of that name. A kind declares its outputs ahead of any spec, so a role named
/// otherwise reaches its URL through the link variables.
const ROLE_URLS: [&str; 3] = ["owner", "worker", "ro"];

/// The outputs (H09 decision 8): the default role `app`'s URL and parts.
const OUTPUTS: &[OutputDecl] = &[
    OutputDecl {
        name: "url",
        secret: true,
    },
    OutputDecl {
        name: "host",
        secret: false,
    },
    OutputDecl {
        name: "port",
        secret: false,
    },
    OutputDecl {
        name: "database",
        secret: false,
    },
    OutputDecl {
        name: "user",
        secret: false,
    },
    OutputDecl {
        name: "password",
        secret: true,
    },
    OutputDecl {
        name: "owner_url",
        secret: true,
    },
    OutputDecl {
        name: "worker_url",
        secret: true,
    },
    OutputDecl {
        name: "ro_url",
        secret: true,
    },
];

/// The outputs that name where the database answers: on a cluster they reach only consumers
/// in its namespace.
const ADDRESS_OUTPUTS: &[&str] = &["host", "url", "owner_url", "worker_url", "ro_url"];

/// The `database` kind.
pub const DATABASE: KindRegistration = KindRegistration::new("database", SCHEMA, compile)
    .data_bearing()
    .with_outputs(OUTPUTS)
    .with_address_outputs(ADDRESS_OUTPUTS)
    .with_output_values(outputs);

/// The name of a database credential's secret: `DB_<RESOURCE>_<PARTS…>`, upper case, every
/// character that is not a letter or a digit turned to `_` (`DB_MAIN_SHOP_APP_A`).
#[must_use]
pub fn secret_name(resource: &str, parts: &[&str]) -> String {
    let mut name = String::from("DB");
    for part in std::iter::once(resource).chain(parts.iter().copied()) {
        name.push('_');
        name.extend(part.chars().map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        }));
    }
    name
}

/// The references a database's credentials live under (decision 17), each pinned to its value at
/// `place` and named after the resource ([`secret_name`]).
#[must_use]
pub fn credentials(spec: &DbSpec, place: Place<'_>) -> Credentials {
    let resource = place.resource;
    let mut out = Credentials {
        admin: Some(place.pinned(secret_name(resource, &["admin"]), ADMIN)),
        monitor: Some(place.pinned(secret_name(resource, &["monitor"]), MONITOR)),
        ..Credentials::default()
    };
    for role in spec.roles_in_force(resource) {
        let database = role.database.clone().unwrap_or_default();
        let values = RoleValues::of(&database, &role.name);
        let at = |slot: Slot| {
            place.pinned(
                secret_name(resource, &[&database, &role.name, slot.as_str()]),
                values.slot(slot),
            )
        };
        out.roles.insert(
            Credentials::key(&database, &role.name),
            RolePasswords {
                a: at(Slot::A),
                b: at(Slot::B),
            },
        );
    }
    out
}

/// The host a database answers on inside its environment: `<resource>.<environment>.internal`,
/// as an app's `internal_host`.
#[must_use]
pub fn internal_host(resource: &str, environment: &str) -> String {
    format!("{resource}.{environment}.internal")
}

/// The host a database answers on inside the cluster it is placed on: the operator's
/// read-write Service, `<resource>-rw.<namespace>.svc` (the `Cluster` is named after the
/// resource; a failover moves the primary behind the Service).
#[must_use]
pub fn cluster_host(resource: &str, namespace: &str) -> String {
    format!("{resource}-rw.{namespace}.svc")
}

/// The namespace of the fleet's shared database cluster (spec 021), which an attached database
/// joins.
const FLEET_NAMESPACE: &str = "databases";

/// Where the database at `place` answers: an attached one on the shared cluster's read-write
/// Service (`<cluster>-rw.databases.svc`), one placed on a cluster in it, else inside
/// its environment.
fn host_of(spec: &DbSpec, place: Place<'_>) -> String {
    if spec.mode == Mode::Attach
        && let Some(cluster) = spec.attach_cluster.as_deref()
    {
        return cluster_host(cluster, FLEET_NAMESPACE);
    }
    match place.cluster_namespace {
        Some(namespace) => cluster_host(place.resource, namespace),
        None => internal_host(place.resource, place.environment),
    }
}

/// What a driver is given for the database at `place`.
pub(crate) fn context(spec: &DbSpec, place: Place<'_>) -> DbCtx {
    let port = port_of(&spec.engine).unwrap_or(0);
    DbCtx {
        resource_id: String::new(),
        resource: place.resource.to_owned(),
        project: place.project.to_owned(),
        environment: place.environment.to_owned(),
        // The workload is target-neutral; a cluster renders its own objects (decision 11) and
        // the licence is checked at placement (decision 9).
        family: Family::Node,
        scope: Scope::Workspace,
        credentials: credentials(spec, place),
        endpoint: Endpoint {
            host: host_of(spec, place),
            port,
        },
        today: time::OffsetDateTime::now_utc().date(),
    }
}

/// The port of `engine`'s catalogue, when its driver is installed.
fn port_of(engine: &str) -> Option<u16> {
    crate::drivers()
        .get(engine)
        .and_then(|d| d.catalog(engine).map(|c| c.port))
}

fn place<'a>(cx: &EnvCtx<'a>, spec: &DbSpec) -> Place<'a> {
    Place {
        workspace: cx.workspace,
        project: cx.project_id,
        environment: cx.environment,
        resource: cx.resource,
        cluster_namespace: cx.cluster_namespace,
        backend: crate::credentials::backend_of(spec),
    }
}

/// The outputs of a database (decision 19) for its first logical database: `host`, `port`,
/// `database` and `user` (slot `a`'s login of `app`) plain; `password` and `url` of `app`, and
/// `owner_url`, `worker_url`, `ro_url` where such a role exists, as the credential slot names them.
/// A value not written yet (the consumer runs seconds after the write) fails where it is read.
pub(crate) fn outputs(spec: &Spec, cx: &EnvCtx<'_>) -> BTreeMap<String, OutputValue> {
    let mut out = BTreeMap::new();
    let Ok(spec) = serde_json::from_value::<DbSpec>(spec.clone()) else {
        return out;
    };
    let at = place(cx, &spec);
    out.insert("host".to_owned(), OutputValue::Plain(host_of(&spec, at)));
    if let Some(port) = port_of(&spec.engine) {
        out.insert("port".to_owned(), OutputValue::Plain(port.to_string()));
    }
    let Some(first) = spec.logical(cx.resource).into_iter().next() else {
        return out;
    };
    out.insert(
        "database".to_owned(),
        OutputValue::Plain(first.name.clone()),
    );
    let roles: Vec<String> = spec
        .roles_in_force(cx.resource)
        .into_iter()
        .filter(|r| r.database.as_deref() == Some(first.name.as_str()))
        .map(|r| r.name)
        .collect();
    if roles.iter().any(|r| r == "app") {
        let app = RoleValues::of(&first.name, "app");
        out.insert(
            "user".to_owned(),
            OutputValue::Plain(RoleNames::of(&first.name, "app").login(Slot::A).to_owned()),
        );
        out.insert(
            "password".to_owned(),
            OutputValue::Secret(at.address(&app.password)),
        );
        out.insert("url".to_owned(), OutputValue::Secret(at.address(&app.url)));
    }
    for role in ROLE_URLS {
        if roles.iter().any(|r| r == role) {
            out.insert(
                format!("{role}_url"),
                OutputValue::Secret(at.address(&RoleValues::of(&first.name, role).url)),
            );
        }
    }
    out
}

fn compile(spec: &Spec, cx: &EnvCtx<'_>, _refs: &dyn Resolver) -> Result<Workload, CompileError> {
    let spec: DbSpec = serde_json::from_value(spec.clone())
        .map_err(|e| vec![Problem::new("", format!("the spec does not read: {e}"))])?;
    let drivers = crate::drivers();
    let Some(driver) = drivers.get(&spec.engine) else {
        let installed: Vec<String> = drivers.catalogs().into_iter().map(|c| c.engine).collect();
        return Err(vec![Problem::new(
            "/engine",
            if installed.is_empty() {
                format!(
                    "no database engine is installed on this platform yet, so `{}` cannot run",
                    spec.engine
                )
            } else {
                format!(
                    "no engine `{}` is installed; this platform has {}",
                    spec.engine,
                    installed.join(", ")
                )
            },
        )]);
    };
    let ctx = context(&spec, place(cx, &spec));
    let host = ctx.endpoint.host.clone();
    let mut workload = driver.compile(&spec, &ctx).map_err(|problems| {
        problems
            .into_iter()
            .map(|p| Problem::new(p.pointer, p.message))
            .collect::<Vec<_>>()
    })?;
    // Spec 026 / H05 decision 5: inside its environment the database answers on the host of the
    // URL its driver writes, which a node gives its process with a port; an attached database
    // and one in a cluster's namespace answer elsewhere.
    let inside = ctx.endpoint.host == internal_host(cx.resource, cx.environment);
    let answers = workload.processes.iter().find(|p| !p.ports.is_empty());
    workload.internal_host = answers.filter(|_| inside).map(|p| InternalHost {
        host: ctx.endpoint.host.clone(),
        process: p.name.clone(),
    });
    // Decision 11: the objects an operator runs the database from on a cluster, for a
    // cluster target to apply in place of the processes. A spec the cluster render refuses
    // (TimescaleDB, a custom image) carries none: placement refuses it on a cluster.
    let cluster = DbCtx {
        family: Family::Kubernetes,
        ..ctx
    };
    if let Ok(Some(objects)) = driver.render_kubernetes(&spec, &cluster) {
        workload.cluster_objects = objects;
    }
    // Spec 089 / H68 decision 12: a database made for an app joins that app's own network on a
    // server too, so the app's helpers reach it, by the host its URL names.
    workload.app_host = spec.app_network.is_some().then_some(host);
    workload.app_network = spec.app_network;
    Ok(workload)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{credentials, secret_name};
    use ever_one_database_engine_api::{Credentials, DbSpec, Slot};
    use ever_one_deploy_api::workload::{SecretAddress, SecretPiece};

    /// The kind compiles through its engine's driver: a fake database becomes the driver's
    /// workload, holding references and no secret value; an engine no driver serves is refused
    /// naming the installed ones; a major past its end of life still compiles (a database made
    /// before then keeps releasing on it:, the refusal of a new one is `eol`'s).
    #[test]
    fn the_kind_compiles_through_the_engines_driver() {
        use std::sync::Arc;

        use ever_one_database_engine_api::DatabaseEngine;
        use ever_one_resources_api::kinds::{EnvCtx, NoReferences};
        use ever_one_resources_api::model::EnvironmentKind;

        let fake: Arc<dyn DatabaseEngine> =
            Arc::new(ever_one_database_engine_api::testing::FakeEngine::new().unwrap());
        crate::drivers().register(&fake);
        let cx = EnvCtx {
            workspace: ever_one_core::WorkspaceId::new(),
            project_id: "prj_1",
            environment: "production",
            environment_kind: EnvironmentKind::Production,
            resource: "main",
            cluster_namespace: None,
        };
        let workload = super::compile(&json!({ "engine": "fake" }), &cx, &NoReferences).unwrap();
        let db = &workload.processes[0];
        assert_eq!(db.image.repository, "fake-db");
        let admin = db.env[0].secret_ref.as_ref().unwrap();
        assert_eq!(admin.name, "DB_MAIN_ADMIN", "a reference, never a value");
        assert_eq!(admin.pinned.len(), 1, "pinned, so a node can fetch it");
        let refused = super::compile(&json!({ "engine": "nope" }), &cx, &NoReferences).unwrap_err();
        assert_eq!(refused[0].pointer, "/engine");
        assert!(refused[0].message.contains("fake"), "{refused:?}");
        let old = super::compile(
            &json!({ "engine": "fake", "version": "1" }),
            &cx,
            &NoReferences,
        )
        .unwrap();
        assert!(
            old.processes[0].image.digest.contains("1111"),
            "major 1's image: {:?}",
            old.processes[0].image
        );

        // Spec 026 / H05 decision 5: the database answers inside its environment on the host of
        // the URL its driver writes, by its process with a port; one in a cluster's namespace
        // names no such host. Spec 089 / H68 decision 12: a database made for an app answers by
        // that host on the app's network too, which the app is given; one made for no app names
        // none there.
        assert_eq!(workload.app_host, None);
        let made_for = json!({ "engine": "fake", "app_network": "shop" });
        let made = super::compile(&made_for, &cx, &NoReferences).unwrap();
        let spec: DbSpec = serde_json::from_value(made_for).unwrap();
        let ctx = super::context(&spec, super::place(&cx, &spec));
        let app = spec
            .roles_in_force(cx.resource)
            .into_iter()
            .find(|r| r.kind == ever_one_database_engine_api::RoleKind::App)
            .unwrap();
        let url = fake
            .connection(
                &spec,
                &ctx,
                &app,
                Slot::A,
                ever_one_database_engine_api::UrlMode::Direct,
            )
            .unwrap();
        assert_eq!(url.host, "main.production.internal");
        let internal = workload.internal_host.clone().unwrap();
        assert_eq!(internal.host, url.host);
        assert_eq!(internal.process, db.name);
        assert!(workload.problems().is_empty(), "{:?}", workload.problems());
        assert_eq!(made.app_host.as_deref(), Some(url.host.as_str()));
        assert_eq!(made.app_network.as_deref(), Some("shop"));
        let in_cluster = EnvCtx {
            cluster_namespace: Some("shop"),
            ..cx
        };
        let placed = super::compile(&json!({ "engine": "fake" }), &in_cluster, &NoReferences);
        assert_eq!(placed.unwrap().internal_host, None);
    }

    /// Decision 17: every credential's reference derives from the resource, one per role and
    /// slot, named so an agent can resolve it (no `/`, upper case) and pinned to its value's
    /// address in the database's own slot.
    #[test]
    fn credentials_are_named_after_the_resource() {
        assert_eq!(
            secret_name("main-db", &["shop", "app", "a"]),
            "DB_MAIN_DB_SHOP_APP_A"
        );
        let workspace = ever_one_core::WorkspaceId::new();
        let spec: DbSpec = serde_json::from_value(json!({ "engine": "fake" })).unwrap();
        let refs = credentials(&spec, place(workspace));
        let admin = refs.admin.unwrap();
        assert_eq!(admin.name, "DB_MAIN_ADMIN");
        let slot = format!("{workspace}/db_prj_1.production.main/_");
        assert_eq!(
            admin.pinned,
            [SecretPiece::Secret(SecretAddress {
                backend: "ever".to_owned(),
                address: format!("{slot}/ADMIN"),
                version: None,
            })]
        );
        let app = refs.roles.get(&Credentials::key("main", "app")).unwrap();
        assert_eq!(app.of(Slot::B).name, "DB_MAIN_MAIN_APP_B");
        assert_eq!(
            app.of(Slot::A).pinned,
            [SecretPiece::Secret(SecretAddress {
                backend: "ever".to_owned(),
                address: format!("{slot}/MAIN_APP_A"),
                version: None,
            })]
        );
        assert_eq!(refs.roles.len(), 2, "owner and app by default");
    }

    /// Decision 19 for the first logical database: the plain parts of `app`'s connection, its
    /// password and URL by address, and `<role>_url` for the listed roles of the standard names
    /// only; a role of another logical database gives none.
    #[test]
    fn the_outputs_are_the_default_roles_connection() {
        use ever_one_resources_api::kinds::OutputValue;

        let workspace = ever_one_core::WorkspaceId::new();
        let slot = format!("{workspace}/db_prj_1.production.main/_");
        let secret = |name: &str| {
            OutputValue::Secret(SecretAddress {
                backend: "ever".to_owned(),
                address: format!("{slot}/{name}"),
                version: None,
            })
        };
        let plain = |text: &str| OutputValue::Plain(text.to_owned());
        let cx = env(workspace);
        let out = super::outputs(&json!({ "engine": "nope", "database": "shop" }), &cx);
        assert_eq!(out["host"], plain("main.production.internal"));
        assert!(!out.contains_key("port"), "no driver, no port");
        assert_eq!(out["database"], plain("shop"));
        assert_eq!(out["user"], plain("shop_app_a"));
        assert_eq!(out["password"], secret("SHOP_APP_PASSWORD"));
        assert_eq!(out["url"], secret("SHOP_APP_URL"));
        assert_eq!(out["owner_url"], secret("SHOP_OWNER_URL"));
        assert!(!out.contains_key("ro_url"));

        let out = super::outputs(
            &json!({ "engine": "nope",
                     "databases": [{ "name": "shop" }, { "name": "logs" }],
                     "roles": [{ "name": "ro", "kind": "ro" },
                               { "name": "reports", "kind": "ro" },
                               { "name": "app", "kind": "app", "database": "logs" }] }),
            &cx,
        );
        assert_eq!(out["ro_url"], secret("SHOP_RO_URL"));
        for absent in ["user", "password", "url", "owner_url", "reports_url"] {
            assert!(!out.contains_key(absent), "{absent}: {out:?}");
        }
    }

    fn place(workspace: ever_one_core::WorkspaceId) -> crate::credentials::Place<'static> {
        crate::credentials::Place {
            workspace,
            project: "prj_1",
            environment: "production",
            resource: "main",
            cluster_namespace: None,
            backend: ever_one_secrets_api::DEFAULT_BACKEND,
        }
    }

    /// Placed on a cluster, the host is the operator's read-write Service in the namespace
    /// the target names; the stored values keep their addresses.
    #[test]
    fn on_a_cluster_the_host_is_the_operators_service() {
        let workspace = ever_one_core::WorkspaceId::new();
        let cx = ever_one_resources_api::kinds::EnvCtx {
            cluster_namespace: Some("ever-prj-1-production"),
            ..env(workspace)
        };
        let spec = json!({ "engine": "nope", "database": "shop" });
        let out = super::outputs(&spec, &cx);
        assert_eq!(
            out["host"],
            ever_one_resources_api::kinds::OutputValue::Plain(
                "main-rw.ever-prj-1-production.svc".to_owned()
            )
        );
        assert_eq!(out["url"], super::outputs(&spec, &env(workspace))["url"]);
        let spec: DbSpec = serde_json::from_value(spec).unwrap();
        assert_eq!(
            super::context(&spec, super::place(&cx, &spec))
                .endpoint
                .host,
            "main-rw.ever-prj-1-production.svc",
            "the driver's endpoint, which the stored URLs are made from"
        );
    }

    /// An attached database answers on the shared cluster's read-write Service, wherever
    /// the target places it, and its credentials are the `openbao` backend's.
    #[test]
    fn an_attached_database_answers_on_the_shared_clusters_service() {
        use ever_one_resources_api::kinds::OutputValue;

        let workspace = ever_one_core::WorkspaceId::new();
        let spec = json!({ "engine": "nope", "mode": "attach", "attach_cluster": "pg",
                           "database": "shop" });
        for namespace in [None, Some("ever-prj-1-production")] {
            let cx = ever_one_resources_api::kinds::EnvCtx {
                cluster_namespace: namespace,
                ..env(workspace)
            };
            let out = super::outputs(&spec, &cx);
            assert_eq!(
                out["host"],
                OutputValue::Plain("pg-rw.databases.svc".to_owned())
            );
            let OutputValue::Secret(url) = &out["url"] else {
                panic!("{out:?}");
            };
            assert_eq!(url.backend, ever_one_secrets_api::ids::OPENBAO);
            let parsed: DbSpec = serde_json::from_value(spec.clone()).unwrap();
            assert_eq!(
                super::context(&parsed, super::place(&cx, &parsed))
                    .endpoint
                    .host,
                "pg-rw.databases.svc",
                "the driver's endpoint, which the stored URLs are made from"
            );
        }
    }

    fn env(
        workspace: ever_one_core::WorkspaceId,
    ) -> ever_one_resources_api::kinds::EnvCtx<'static> {
        ever_one_resources_api::kinds::EnvCtx {
            workspace,
            project_id: "prj_1",
            environment: "production",
            environment_kind: ever_one_resources_api::model::EnvironmentKind::Production,
            resource: "main",
            cluster_namespace: None,
        }
    }
}
