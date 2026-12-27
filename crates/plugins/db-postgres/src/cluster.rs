//! `PostgreSQL` on a Kubernetes cluster (spec 035 / H14 decision 11): the objects the
//! `CloudNativePG` operator runs a database from, in place of the node workload.
//!
//! - **`Cluster`**: `instances: 1`, `enableSuperuserAccess: false` (the platform reaches the
//!   database through the operator's own superuser on the pod's socket, never a password), the
//!   operand image of the major and flavour as `<repository>:<tag>@<digest>` (the operator reads
//!   the major from the tag and refuses a digest alone), the data on the cluster's own claim of
//!   the asked size, the spec's CPU and memory as requests and limits, the tuning of the node
//!   workload as `postgresql.parameters`. `bootstrap.initdb` makes the first logical database,
//!   owned by its first role's slot `a` login.
//! - **`managed.roles`**: per role its group (`NOLOGIN`) and both logins, members of it, with the
//!   role's connection limit; slot `a` logs in with its password Secret, slot `b` does not until a
//!   rotation.
//! - **A `Database`** per further logical database, owned by its first role's group.
//! - **A `Secret`** per slot `a` login (`kubernetes.io/basic-auth`): its `username`, and in the
//!   annotation `one.ever.co/secret-refs` the reference of each key the cluster target fills
//!   just in time (`password`). A rendered object never holds a secret value (A-H14-6).
//!
//! What the operator does not express (a login's `SET role`, statement timeouts, grants,
//! extensions) runs through the target's `exec` as on a node.
//!
//! **Attach** (decision 12) adds a database to a cluster the target holds, in place of
//! a cluster of its own: per logical database a `Database` on that cluster (reclaim `retain`), the
//! role Secrets as above, and a `Cluster` object named after it that holds only the roles to add
//! to its `managed.roles`. Every object carries [`ATTACH`] naming the cluster; the target writes
//! them into the cluster's namespace and never the `Cluster` itself (on the fleet a person adds
//! the roles).
//!
//! The operand images are the operator project's own (Apache-2.0): its `standard` image carries
//! `pgvector`, so `standard` and `vector` share it; `PostGIS` has images of its own. `TimescaleDB` has
//! none, so a `timescale` database runs on a node target only.

use std::collections::BTreeMap;

use ever_one_database_engine_api::{DbCtx, DbSpec, Problem, RoleNames, RoleSpec, Slot, resolve};
use ever_one_deploy_api::workload::{ATTACH_ANNOTATION as ATTACH, SecretRef};
use serde_json::{Value, json};

use crate::engine::{PostgresEngine, Tuning};

/// The annotation that maps a rendered Secret's keys to the references the target fills.
pub const SECRET_REFS: &str = ever_one_deploy_api::workload::SECRET_REFS_ANNOTATION;

/// The operator's API version.
const CNPG: &str = "postgresql.cnpg.io/v1";

/// The operand image of each major and flavour, `<repository>:<tag>@<digest>` (the tag
/// tells the operator the major).
const IMAGES: &[(&str, &str, &str)] = &[
    (
        "15",
        "standard",
        "ghcr.io/cloudnative-pg/postgresql:15-standard-trixie@sha256:3317fc8aeb05409518ba57b871de9a6032dc98d15c5697ed470588f9380f89af",
    ),
    (
        "16",
        "standard",
        "ghcr.io/cloudnative-pg/postgresql:16-standard-trixie@sha256:c1d2ebeaf7b254264bdb63997270cc9d5e007ba5be4efe6112ae801d1ad68118",
    ),
    (
        "17",
        "standard",
        "ghcr.io/cloudnative-pg/postgresql:17-standard-trixie@sha256:14f7842047c843a1a055024c0ba63a8740b08f886ab3fc2e1d2bb87af0988b67",
    ),
    (
        "18",
        "standard",
        "ghcr.io/cloudnative-pg/postgresql:18-standard-trixie@sha256:1abcfd1cac6d53cda5185706819aab36d66a4ed88e99fc2ae44ab0826aa99f00",
    ),
    (
        "15",
        "postgis",
        "ghcr.io/cloudnative-pg/postgis:15-3.6-standard-trixie@sha256:8e7f7463b0f99592378c97b8388eab2ddc424f902b401d98475c580b9eaff114",
    ),
    (
        "16",
        "postgis",
        "ghcr.io/cloudnative-pg/postgis:16-3.6-standard-trixie@sha256:b7eb0a782570f5d04e6f7c6af6927002c532f9175c5879ed2aead61c51daae6f",
    ),
    (
        "17",
        "postgis",
        "ghcr.io/cloudnative-pg/postgis:17-3.6-standard-trixie@sha256:73593f14ce3ef6f5401a9867e6bbbcd9b8814029435d8d9dd32104458e06f769",
    ),
    (
        "18",
        "postgis",
        "ghcr.io/cloudnative-pg/postgis:18-3.6-standard-trixie@sha256:17f7fe666f6048120ed1a04f21e34791ed1ea5d7ddec83bab0931d4adf0748f0",
    ),
];

/// The operand image of `major` and `flavour`: `vector` runs the `standard` image (it carries
/// `pgvector`); `None` for a flavour the operator has no image of (`timescale`).
#[must_use]
pub fn image(major: &str, flavour: &str) -> Option<&'static str> {
    let flavour = if flavour == "vector" {
        "standard"
    } else {
        flavour
    };
    IMAGES
        .iter()
        .find(|(m, f, _)| *m == major && *f == flavour)
        .map(|(_, _, image)| *image)
}

/// A Kubernetes object name from parts: lower case, `_` and anything else not allowed as `-`.
fn name(parts: &[&str]) -> String {
    let joined = parts.join("-").to_ascii_lowercase();
    let mut out: String = joined
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    out.truncate(63);
    out.trim_matches('-').to_owned()
}

/// The Secret a role's slot `a` login reads its password from.
#[must_use]
pub fn secret_name(resource: &str, role: &RoleSpec) -> String {
    name(&[
        resource,
        role.database.as_deref().unwrap_or(""),
        &role.name,
        "a",
    ])
}

fn secret(resource: &str, role: &RoleSpec, password: &SecretRef) -> Value {
    let login = RoleNames::of(role.database.as_deref().unwrap_or(""), &role.name).login_a;
    let refs = serde_json::to_string(&BTreeMap::from([("password", password)])).unwrap_or_default();
    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": secret_name(resource, role),
            "annotations": { SECRET_REFS: refs }
        },
        "type": "kubernetes.io/basic-auth",
        "stringData": { "username": login }
    })
}

fn managed_roles(roles: &[RoleSpec], resource: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for role in roles {
        let names = RoleNames::of(role.database.as_deref().unwrap_or(""), &role.name);
        let limit = role.conn_limit();
        out.push(json!({ "name": names.group, "ensure": "present", "login": false }));
        out.push(json!({
            "name": names.login(Slot::A), "ensure": "present", "login": true,
            "inRoles": [names.group], "connectionLimit": limit,
            "passwordSecret": { "name": secret_name(resource, role) }
        }));
        out.push(json!({
            "name": names.login(Slot::B), "ensure": "present", "login": false,
            "inRoles": [names.group], "connectionLimit": limit
        }));
    }
    out
}

/// The owner of each logical database: its `owner` role, else its first role.
fn owner_of<'a>(roles: &'a [RoleSpec], database: &str) -> Option<&'a RoleSpec> {
    let in_db = || {
        roles
            .iter()
            .filter(|r| r.database.as_deref() == Some(database))
    };
    in_db()
        .find(|r| r.kind == ever_one_database_engine_api::RoleKind::Owner)
        .or_else(|| in_db().next())
}

/// The role Secrets of `roles` (slot `a`, by reference).
fn secrets(resource: &str, roles: &[RoleSpec], cx: &DbCtx) -> Result<Vec<Value>, Vec<Problem>> {
    roles
        .iter()
        .map(|role| {
            let passwords = cx.credentials.role(role).ok_or_else(|| {
                vec![Problem::new(
                    "/roles",
                    format!("no password reference for `{}`", role.name),
                )]
            })?;
            Ok(secret(resource, role, &passwords.a))
        })
        .collect()
}

/// The objects that attach `spec` into the cluster it names (see the module documentation).
///
/// # Errors
/// A spec without `attach_cluster`, a logical database without a role to own it, a role without
/// a password reference.
pub fn render_attach(spec: &DbSpec, cx: &DbCtx) -> Result<Vec<Value>, Vec<Problem>> {
    let cluster = spec
        .attach_cluster
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| {
            vec![Problem::new(
                "/attach_cluster",
                "`attach` names the cluster to attach into",
            )]
        })?;
    let resource = cx.resource.as_str();
    let roles = spec.roles_in_force(resource);
    let mut objects = secrets(resource, &roles, cx)?;
    objects.push(json!({
        "apiVersion": CNPG,
        "kind": "Cluster",
        "metadata": { "name": cluster },
        "spec": { "managed": { "roles": managed_roles(&roles, resource) } }
    }));
    for database in spec.logical(resource) {
        let owner = owner_of(&roles, &database.name).ok_or_else(|| {
            vec![Problem::new(
                "/roles",
                format!(
                    "the logical database `{}` needs a role to own it",
                    database.name
                ),
            )]
        })?;
        objects.push(json!({
            "apiVersion": CNPG,
            "kind": "Database",
            "metadata": { "name": name(&[resource, &database.name]) },
            "spec": {
                "name": database.name,
                "owner": RoleNames::of(&database.name, &owner.name).group,
                "cluster": { "name": cluster },
                "ensure": "present",
                "databaseReclaimPolicy": "retain"
            }
        }));
    }
    for object in &mut objects {
        object["metadata"]["annotations"][ATTACH] = json!(cluster);
    }
    Ok(objects)
}

/// The objects that run `spec` on a cluster (see the module documentation).
///
/// # Errors
/// What the catalogue cannot give, a flavour the operator has no image of, a custom image (the
/// operator runs its own operand images), a role without a password reference, a spec with no
/// role on its first logical database.
pub fn render(
    engine: &PostgresEngine,
    spec: &DbSpec,
    cx: &DbCtx,
) -> Result<Vec<Value>, Vec<Problem>> {
    let catalog = engine.postgres()?;
    let resolved = resolve(spec, catalog, cx.today)?;
    if spec.image_override.is_some() {
        return Err(vec![Problem::new(
            "/image_override",
            "on a cluster the operator runs its own images: a custom image runs on a node target",
        )]);
    }
    let image = image(&resolved.major, &resolved.flavour).ok_or_else(|| {
        vec![Problem::new(
            "/flavour",
            format!(
                "`{}` has no image the cluster operator runs: it runs on a node target",
                resolved.flavour
            ),
        )]
    })?;
    let resource = cx.resource.as_str();
    let roles = spec.roles_in_force(resource);
    let logical = spec.logical(resource);
    let first = logical.first().map(|l| l.name.clone()).unwrap_or_default();
    let first_owner = owner_of(&roles, &first).ok_or_else(|| {
        vec![Problem::new(
            "/roles",
            format!("the logical database `{first}` needs a role to own it"),
        )]
    })?;
    let mut objects = secrets(resource, &roles, cx)?;
    let tuning = Tuning::for_memory(resolved.memory_mib);
    let owner_login = RoleNames::of(&first, &first_owner.name).login_a;
    objects.push(json!({
        "apiVersion": CNPG,
        "kind": "Cluster",
        "metadata": { "name": resource },
        "spec": {
            "instances": 1,
            "imageName": image,
            "enableSuperuserAccess": false,
            "storage": { "size": format!("{}Gi", resolved.storage_gib) },
            "resources": {
                "requests": { "cpu": format!("{}m", resolved.cpu_millis), "memory": format!("{}Mi", resolved.memory_mib) },
                "limits": { "cpu": format!("{}m", resolved.cpu_millis), "memory": format!("{}Mi", resolved.memory_mib) }
            },
            "postgresql": { "parameters": {
                "max_connections": tuning.max_connections.to_string(),
                "shared_buffers": format!("{}MB", tuning.shared_buffers_mib),
                "effective_cache_size": format!("{}MB", tuning.effective_cache_mib),
                "maintenance_work_mem": format!("{}MB", tuning.maintenance_mib),
                "work_mem": format!("{}MB", tuning.work_mib),
                "timezone": "UTC",
                "log_timezone": "UTC"
            } },
            "bootstrap": { "initdb": {
                "database": first,
                "owner": owner_login,
                "secret": { "name": secret_name(resource, first_owner) }
            } },
            "managed": { "roles": managed_roles(&roles, resource) }
        }
    }));
    for database in logical.iter().skip(1) {
        let owner = owner_of(&roles, &database.name).map_or_else(
            || RoleNames::of(&first, &first_owner.name).group,
            |r| RoleNames::of(&database.name, &r.name).group,
        );
        objects.push(json!({
            "apiVersion": CNPG,
            "kind": "Database",
            "metadata": { "name": name(&[resource, &database.name]) },
            "spec": { "name": database.name, "owner": owner, "cluster": { "name": resource } }
        }));
    }
    Ok(objects)
}

#[cfg(test)]
mod tests {
    use ever_one_database_engine_api::{
        Credentials, DbSpec, RoleNames, RolePasswords, Slot, testing::test_cx,
    };
    use ever_one_deploy_api::workload::{ATTACH_ANNOTATION, SecretRef};
    use serde_json::{Value, json};

    use super::{SECRET_REFS, image, render, render_attach};
    use crate::engine::PostgresEngine;

    fn cx(spec: &DbSpec) -> ever_one_database_engine_api::DbCtx {
        let mut cx = test_cx("main");
        let mut credentials = Credentials::default();
        for role in spec.roles_in_force("main") {
            let database = role.database.clone().unwrap_or_default();
            let at = |slot: &str| SecretRef::named(format!("{database}_{}_{slot}", role.name));
            credentials.roles.insert(
                Credentials::key(&database, &role.name),
                RolePasswords {
                    a: at("A"),
                    b: at("B"),
                },
            );
        }
        cx.credentials = credentials;
        cx
    }

    fn of_kind<'a>(objects: &'a [Value], kind: &str) -> Vec<&'a Value> {
        objects.iter().filter(|o| o["kind"] == kind).collect()
    }

    /// A database becomes a `Cluster` of one instance on the operand image by tag and digest,
    /// without superuser access, its sizes, its first logical database made by initdb for its
    /// owner's slot `a`, both slots of every role managed, a Secret per slot `a` login holding
    /// only its username and its password's reference, and a `Database` per further logical
    /// database owned by that database's group.
    #[test]
    fn a_database_renders_as_an_operator_cluster() {
        let engine = PostgresEngine::new().unwrap();
        let spec: DbSpec = serde_json::from_value(json!({ "engine": "postgres",
            "databases": [{ "name": "main" }, { "name": "logs" }], "storage_gib": 3,
            "memory_mib": 1024, "cpu_millis": 500 }))
        .unwrap();
        let objects = render(&engine, &spec, &cx(&spec)).unwrap();

        let cluster = of_kind(&objects, "Cluster")[0];
        let s = &cluster["spec"];
        assert_eq!(cluster["metadata"]["name"], "main");
        assert_eq!(s["instances"], 1);
        assert_eq!(s["enableSuperuserAccess"], false);
        let image_name = s["imageName"].as_str().unwrap();
        assert!(
            image_name.starts_with("ghcr.io/cloudnative-pg/postgresql:18-"),
            "{image_name}"
        );
        assert!(
            image_name.contains("@sha256:"),
            "tag and digest: {image_name}"
        );
        assert_eq!(s["storage"]["size"], "3Gi");
        assert_eq!(
            s["resources"]["limits"],
            json!({ "cpu": "500m", "memory": "1024Mi" })
        );
        assert_eq!(s["postgresql"]["parameters"]["shared_buffers"], "256MB");
        assert_eq!(
            s["bootstrap"]["initdb"],
            json!({ "database": "main", "owner": "main_owner_a", "secret": { "name": "main-main-owner-a" } })
        );
        let roles = s["managed"]["roles"].as_array().unwrap();
        assert_eq!(
            roles.len(),
            12,
            "owner and app on two databases, three roles each"
        );
        let app_a = roles.iter().find(|r| r["name"] == "main_app_a").unwrap();
        assert_eq!(app_a["login"], true);
        assert_eq!(app_a["inRoles"], json!(["main_app"]));
        assert_eq!(app_a["connectionLimit"], 20);
        assert_eq!(
            app_a["passwordSecret"],
            json!({ "name": "main-main-app-a" })
        );
        let app_b = roles.iter().find(|r| r["name"] == "main_app_b").unwrap();
        assert_eq!(app_b["login"], false, "slot b waits for a rotation");
        assert!(app_b.get("passwordSecret").is_none());

        let secrets = of_kind(&objects, "Secret");
        assert_eq!(secrets.len(), 4, "a Secret per slot a login");
        let app = secrets
            .iter()
            .find(|s| s["metadata"]["name"] == "main-main-app-a")
            .unwrap();
        assert_eq!(app["type"], "kubernetes.io/basic-auth");
        assert_eq!(
            app["stringData"],
            json!({ "username": "main_app_a" }),
            "no value"
        );
        let refs: Value = serde_json::from_str(
            app["metadata"]["annotations"][SECRET_REFS]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(refs["password"]["name"], "main_app_A");

        let databases = of_kind(&objects, "Database");
        assert_eq!(databases.len(), 1, "the first is initdb's");
        assert_eq!(
            databases[0]["spec"],
            json!({ "name": "logs", "owner": "logs_owner", "cluster": { "name": "main" } })
        );
        assert_eq!(databases[0]["metadata"]["name"], "main-logs");
    }

    /// The operand image per flavour: `vector` runs the `standard` one, `PostGIS` its own, and a
    /// flavour without one (`TimescaleDB`) or a custom image is refused on a cluster by pointer.
    #[test]
    fn a_flavour_runs_on_a_cluster_only_where_the_operator_has_its_image() {
        assert_eq!(image("17", "vector"), image("17", "standard"));
        assert!(image("16", "postgis").unwrap().contains("/postgis:16-"));
        assert_eq!(image("17", "timescale"), None);
        let engine = PostgresEngine::new().unwrap();
        for (spec, pointer) in [
            (
                json!({ "engine": "postgres", "version": "17", "flavour": "timescale" }),
                "/flavour",
            ),
            (
                json!({ "engine": "postgres", "image_override": format!("registry.example.com/pg@sha256:{}", "a".repeat(64)) }),
                "/image_override",
            ),
        ] {
            let spec: DbSpec = serde_json::from_value(spec).unwrap();
            let refused = render(&engine, &spec, &cx(&spec)).unwrap_err();
            assert_eq!(refused[0].pointer, pointer, "{refused:?}");
        }
    }

    /// An attached database is, on the cluster it names, a role Secret per slot `a` login, a
    /// `Cluster` object holding only the roles to add (both slots and the group of each role), and
    /// a retained `Database` per logical database owned by its group; every object names the
    /// cluster in its annotation, and none carries a namespace, an image or a size. A spec without
    /// the cluster is refused by its pointer.
    #[test]
    fn an_attached_database_is_its_roles_and_databases_in_the_named_cluster() {
        let spec: DbSpec = serde_json::from_value(json!({
            "engine": "postgres", "mode": "attach", "attach_cluster": "pg"
        }))
        .unwrap();
        let objects = render_attach(&spec, &cx(&spec)).unwrap();
        assert!(
            objects
                .iter()
                .all(|o| o["metadata"]["annotations"][ATTACH_ANNOTATION] == "pg"
                    && o["metadata"]["namespace"].is_null()),
            "{objects:#?}"
        );
        let clusters = of_kind(&objects, "Cluster");
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0]["metadata"]["name"], "pg");
        assert_eq!(
            clusters[0]["spec"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["managed"],
            "only the roles to add: {:#}",
            clusters[0]
        );
        let roles = spec.roles_in_force("main");
        let managed = clusters[0]["spec"]["managed"]["roles"].as_array().unwrap();
        assert_eq!(managed.len(), roles.len() * 3, "{managed:#?}");
        let owner = roles
            .iter()
            .find(|r| r.kind == ever_one_database_engine_api::RoleKind::Owner)
            .unwrap();
        let names = RoleNames::of(owner.database.as_deref().unwrap_or(""), &owner.name);
        let login = managed
            .iter()
            .find(|r| r["name"] == names.login(Slot::A))
            .unwrap();
        assert_eq!(login["inRoles"], json!([names.group]));
        assert!(login["passwordSecret"]["name"].is_string(), "{login}");
        let secrets = of_kind(&objects, "Secret");
        assert_eq!(secrets.len(), roles.len());
        assert!(
            secrets
                .iter()
                .all(|s| s["stringData"].get("password").is_none()
                    && s["metadata"]["annotations"][SECRET_REFS].is_string()),
            "{secrets:#?}"
        );
        let databases = of_kind(&objects, "Database");
        assert_eq!(databases.len(), 1);
        assert_eq!(databases[0]["spec"]["cluster"]["name"], "pg");
        assert_eq!(databases[0]["spec"]["owner"], names.group.as_str());
        assert_eq!(databases[0]["spec"]["databaseReclaimPolicy"], "retain");

        let mut unnamed = spec.clone();
        unnamed.attach_cluster = None;
        assert_eq!(
            render_attach(&unnamed, &cx(&unnamed)).unwrap_err()[0].pointer,
            "/attach_cluster"
        );
    }
}
