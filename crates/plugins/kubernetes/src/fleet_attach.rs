//! Spec 035 / H14: a database attached into the fleet's shared cluster, written to
//! the fleet's `apps/databases` folder, the `databases` Argo CD application's. That folder also
//! holds the cluster's own definition (`cluster-<name>.yaml`), and the cluster hosts production
//! databases, so the change is new files only, never an edit of another:
//!
//! - each logical database is a file `database-<name>.yaml` (the folder's pattern) in namespace
//!   `databases`, and each login's password Secret a file `externalsecret-<name>.yaml`: an
//!   `ExternalSecret` over the store the target names (`external_store`), reading the entry the
//!   `openbao` backend keeps the password in (`<prefix>/<address>`, field `value`), into a
//!   `kubernetes.io/basic-auth` Secret labelled for the operator to reload; every file carries the
//!   cluster it joins (`one.ever.co/attach-into`), and a file of its name without it is someone
//!   else's and refused;
//! - a password that does not live in the `openbao` backend is refused (`attach_secret_store`):
//!   the store reads nothing else;
//! - a logical database's name that the folder already declares (another `Database`, the
//!   cluster's `initdb` database) or that `PostgreSQL` keeps for itself is refused, as is a Secret
//!   name the folder already declares: a `Database` with `ensure: present` takes over a database
//!   of its name, owner and all;
//! - the roles are never written: the cluster's file is not One's to edit. Roles it lacks, or
//!   holds otherwise, are the hand step the change names (the exact `spec.managed.roles` entries,
//!   then a manual sync of the `databases` application); the `Database` waits for its owner. A
//!   role that is another's is refused rather than named: one the operator keeps, the cluster's
//!   `initdb` owner, or a held entry this change's Secrets do not back that it would change;
//! - a folder with a `kustomization.yaml` (decision 13's patch files) is not written yet.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use ever_one_deploy_api::workload::{
    ATTACH_ANNOTATION, SECRET_REFS_ANNOTATION, SecretPiece, SecretRef, Workload,
};
use ever_one_secrets_api::KvLocation;
use serde_json::{Map, Value, json};

/// The fleet's databases folder (spec 021), from the repository's root.
pub(crate) const FOLDER: &str = "apps/databases";

/// The namespace of the fleet's databases.
const NAMESPACE: &str = "databases";

/// Database names `PostgreSQL` keeps for itself.
const RESERVED: [&str; 3] = ["postgres", "template0", "template1"];

/// The secrets backend whose values the fleet's store reads.
const BACKEND: &str = ever_one_secrets_api::ids::OPENBAO;

/// The store the fleet's `ExternalSecret`s read through: its name (a `ClusterSecretStore`), and
/// where the `openbao` backend keeps its values in it.
pub(crate) struct Store<'a> {
    /// The `ClusterSecretStore`'s name.
    pub(crate) name: &'a str,
    /// The backend's mount and prefix.
    pub(crate) location: &'a KvLocation,
}

/// What an attached database changes in the folder: the files to write, and the hand step the
/// change leaves (the roles the cluster does not hold yet).
#[derive(Debug, Default)]
pub(crate) struct Change {
    /// The file's name in the folder → its YAML.
    pub(crate) write: BTreeMap<String, String>,
    /// The roles to add by hand, when the cluster lacks some.
    pub(crate) hand_step: Option<String>,
}

/// The cluster `workload` attaches into, when it is an attached database's.
pub(crate) fn cluster_of(workload: &Workload) -> Option<&str> {
    workload
        .cluster_objects
        .iter()
        .find_map(|o| o["metadata"]["annotations"][ATTACH_ANNOTATION].as_str())
}

fn kind(object: &Value) -> &str {
    object["kind"].as_str().unwrap_or_default()
}

fn name(object: &Value) -> &str {
    object["metadata"]["name"].as_str().unwrap_or_default()
}

/// The files of an attached workload: each `Database`, and each role Secret as its
/// `ExternalSecret`. The file's name in the folder → its YAML.
///
/// # Errors
/// A name a file cannot carry; a password the store cannot read (`attach_secret_store`).
pub(crate) fn files(
    workload: &Workload,
    store: &Store<'_>,
) -> Result<BTreeMap<String, String>, String> {
    let mut files = BTreeMap::new();
    for object in &workload.cluster_objects {
        let (prefix, mut object) = match kind(object) {
            "Database" => ("database", object.clone()),
            "Secret" => ("externalsecret", external_secret(object, store)?),
            _ => continue,
        };
        let name = name(&object).to_owned();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(format!(
                "attach_refused: the `{}` `{name}` has no name a file can carry",
                kind(&object)
            ));
        }
        object["metadata"]["namespace"] = Value::String(NAMESPACE.to_owned());
        let text = serde_norway::to_string(&object).map_err(|e| e.to_string())?;
        files.insert(format!("{prefix}-{name}.yaml"), text);
    }
    Ok(files)
}

/// A role's password Secret as the `ExternalSecret` that makes it from the store.
fn external_secret(secret: &Value, store: &Store<'_>) -> Result<Value, String> {
    let secret_name = name(secret);
    let refs: BTreeMap<String, SecretRef> = secret["metadata"]["annotations"]
        [SECRET_REFS_ANNOTATION]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    let address = match refs.get("password").map(|r| r.pinned.as_slice()) {
        Some([SecretPiece::Secret(at)]) if at.backend == BACKEND => at.address.clone(),
        Some([SecretPiece::Secret(at)]) => {
            return Err(format!(
                "attach_secret_store: the password of `{secret_name}` lives in the `{}` secrets backend, and the fleet's store `{}` reads only the `{BACKEND}` backend's values, where an attached database keeps its credentials (spec 035 / H14)",
                at.backend, store.name
            ));
        }
        _ => {
            return Err(format!(
                "attach_secret_store: the Secret `{secret_name}` names no stored password the fleet's store `{}` can read (spec 035 / H14)",
                store.name
            ));
        }
    };
    let Some(username) = secret["stringData"]["username"].as_str() else {
        return Err(format!(
            "attach_refused: the Secret `{secret_name}` names no login (`stringData.username`)"
        ));
    };
    let prefix = store.location.prefix.trim_matches('/');
    let key = if prefix.is_empty() {
        address
    } else {
        format!("{prefix}/{address}")
    };
    Ok(json!({
        "apiVersion": "external-secrets.io/v1",
        "kind": "ExternalSecret",
        "metadata": {
            "name": secret_name,
            "annotations": {
                ATTACH_ANNOTATION: secret["metadata"]["annotations"][ATTACH_ANNOTATION].clone()
            }
        },
        "spec": {
            "data": [{
                "secretKey": "password",
                "remoteRef": {
                    "conversionStrategy": "Default",
                    "decodingStrategy": "None",
                    "key": key,
                    "metadataPolicy": "None",
                    "property": "value"
                }
            }],
            "refreshInterval": "1h",
            "secretStoreRef": { "kind": "ClusterSecretStore", "name": store.name },
            "target": {
                "creationPolicy": "Owner",
                "deletionPolicy": "Retain",
                "name": secret_name,
                "template": {
                    "type": "kubernetes.io/basic-auth",
                    "metadata": { "labels": { "cnpg.io/reload": "true" } },
                    "data": {
                        "username": username,
                        "password": "{{ .password }}"
                    }
                }
            }
        }
    }))
}

/// The objects a file of the folder holds: a JSON object, or one or more YAML documents.
fn objects(text: &str) -> Option<Vec<Value>> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(vec![value]);
    }
    if let Ok(doc) = ever_one_yaml::load(text) {
        return Some(doc.as_ref().map(as_json).into_iter().collect());
    }
    // Several documents: each read alone, under the same limits.
    let mut out = Vec::new();
    let mut doc = String::new();
    for line in text.lines().chain(std::iter::once("---")) {
        if line.trim_end() == "---" {
            if let Some(value) = ever_one_yaml::load(&doc).ok()?.as_ref().map(as_json) {
                out.push(value);
            }
            doc.clear();
        } else {
            doc.push_str(line);
            doc.push('\n');
        }
    }
    Some(out)
}

/// A YAML tree as JSON (keys as their text).
fn as_json(yaml: &ever_one_yaml::Yaml) -> Value {
    use ever_one_yaml::Yaml;
    match yaml {
        Yaml::String(s) => Value::String(s.clone()),
        Yaml::Integer(i) => Value::from(*i),
        Yaml::Real(r) => r
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map_or_else(|| Value::String(r.clone()), Value::Number),
        Yaml::Boolean(b) => Value::Bool(*b),
        Yaml::Array(items) => Value::Array(items.iter().map(as_json).collect()),
        Yaml::Hash(entries) => Value::Object(
            entries
                .iter()
                .map(|(k, v)| {
                    let key = match as_json(k) {
                        Value::String(s) => s,
                        other => other.to_string(),
                    };
                    (key, as_json(v))
                })
                .collect::<Map<String, Value>>(),
        ),
        _ => Value::Null,
    }
}

/// The database and Secret names the folder declares already (other than in the files `ours`
/// writes), each with the file that declares it: the cluster's initial database, and every
/// `Database`, `Secret` and `ExternalSecret` (its own name and its target's).
type Declared = BTreeMap<String, String>;

fn declared(
    folder: &BTreeMap<String, String>,
    ours: &BTreeMap<String, String>,
    held: &Value,
    cluster_file: &str,
) -> Result<(Declared, Declared), String> {
    let mut databases = Declared::new();
    let mut secrets = Declared::new();
    if let Some(initdb) = held["spec"]["bootstrap"]["initdb"]["database"].as_str() {
        databases.insert(initdb.to_owned(), cluster_file.to_owned());
    }
    for (file, text) in folder {
        if ours.contains_key(file) {
            continue;
        }
        let Some(found) = objects(text) else {
            return Err(format!(
                "attach_refused: `{FOLDER}/{file}` cannot be read to check the names it declares"
            ));
        };
        for object in &found {
            let names = match kind(object) {
                "Database" => vec![object["spec"]["name"].as_str(), Some(name(object))],
                "Secret" => vec![Some(name(object))],
                "ExternalSecret" => vec![
                    Some(name(object)),
                    object["spec"]["target"]["name"].as_str(),
                ],
                _ => continue,
            };
            let into = if kind(object) == "Database" {
                &mut databases
            } else {
                &mut secrets
            };
            for declared in names.into_iter().flatten() {
                into.insert(declared.to_owned(), file.clone());
            }
        }
    }
    Ok((databases, secrets))
}

/// What `workload` changes in the folder that holds `folder` (its files by their name in it):
/// the files to write and the hand step, or why it cannot be written.
///
/// # Errors
/// The refusal, as the module documentation says.
pub(crate) fn changes(
    workload: &Workload,
    folder: &BTreeMap<String, String>,
    store: &Store<'_>,
) -> Result<Change, String> {
    let cluster = cluster_of(workload).unwrap_or_default();
    if folder.contains_key("kustomization.yaml") {
        return Err(format!(
            "attach_kustomized: `{FOLDER}` lists its files in a `kustomization.yaml`, and an attached database is written there through patch files (spec 035 decision 13), which this build does not write yet (spec 035 / H14)"
        ));
    }
    let cluster_file = format!("cluster-{cluster}.yaml");
    let Some(cluster_text) = folder.get(&cluster_file) else {
        return Err(format!(
            "attach_refused: `{FOLDER}` has no `{cluster_file}`, the definition of the cluster `{cluster}` the database joins"
        ));
    };
    let held = objects(cluster_text)
        .unwrap_or_default()
        .into_iter()
        .find(|o| kind(o) == "Cluster" && name(o) == cluster)
        .ok_or_else(|| {
            format!(
                "attach_refused: `{FOLDER}/{cluster_file}` defines no `Cluster` named `{cluster}`"
            )
        })?;

    let ours = files(workload, store)?;
    let (databases, secrets) = declared(folder, &ours, &held, &cluster_file)?;
    for object in &workload.cluster_objects {
        let taken = match kind(object) {
            "Database" => {
                let database = object["spec"]["name"].as_str().unwrap_or_default();
                if RESERVED.contains(&database) {
                    return Err(format!(
                        "attach_refused: `{database}` is a database `PostgreSQL` keeps for itself; name the logical database otherwise"
                    ));
                }
                [database, name(object)]
                    .into_iter()
                    .find_map(|n| databases.get(n).map(|file| (n, file)))
            }
            "Secret" => secrets.get(name(object)).map(|file| (name(object), file)),
            _ => None,
        };
        if let Some((taken, file)) = taken {
            return Err(format!(
                "attach_refused: `{FOLDER}/{file}` already declares `{taken}` on the shared cluster, and an attached database never takes over another's; name the database otherwise"
            ));
        }
    }
    let mut write = BTreeMap::new();
    for (file, text) in ours {
        match folder.get(&file) {
            Some(current) if *current == text => {}
            Some(current) => {
                let mine = objects(current).unwrap_or_default().iter().any(|o| {
                    o["metadata"]["annotations"][ATTACH_ANNOTATION].as_str() == Some(cluster)
                });
                if !mine {
                    return Err(format!(
                        "attach_refused: `{FOLDER}/{file}` exists and was not written by Ever One; Ever One does not write over it"
                    ));
                }
                write.insert(file, text);
            }
            None => {
                write.insert(file, text);
            }
        }
    }

    let gap = role_gap(workload, &held, &cluster_file)?;
    let hand_step = (!gap.missing.is_empty() || !gap.differing.is_empty())
        .then(|| hand_step(cluster, &cluster_file, &gap));
    Ok(Change { write, hand_step })
}

/// The roles the cluster's file lacks, and those it holds otherwise than the attach needs.
struct RoleGap {
    /// The entries to add, as the attach needs them.
    missing: Vec<Value>,
    /// The entries held otherwise: as the attach needs them.
    differing: Vec<Value>,
}

/// Role names the operator keeps for itself.
const RESERVED_ROLES: [&str; 2] = ["postgres", "streaming_replica"];

/// The roles the attach needs that `held` lacks or holds otherwise.
///
/// # Errors
/// A role that is another's, which the hand step would take over: one the operator keeps, the
/// cluster's `initdb` owner, or a held entry whose password Secret is not one this change writes.
fn role_gap(workload: &Workload, held: &Value, cluster_file: &str) -> Result<RoleGap, String> {
    let held_roles = held["spec"]["managed"]["roles"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let owner = held["spec"]["bootstrap"]["initdb"]["owner"].as_str();
    let ours: BTreeSet<&str> = workload
        .cluster_objects
        .iter()
        .filter(|o| kind(o) == "Secret")
        .map(name)
        .collect();
    let wanted = workload
        .cluster_objects
        .iter()
        .filter(|o| kind(o) == "Cluster")
        .flat_map(|o| {
            o["spec"]["managed"]["roles"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        });
    let mut gap = RoleGap {
        missing: Vec::new(),
        differing: Vec::new(),
    };
    for role in wanted {
        let role_name = role["name"].as_str().unwrap_or_default();
        let held_role = held_roles.iter().find(|h| h["name"] == role["name"]);
        let same = held_role.is_some_and(|h| {
            role.as_object()
                .is_some_and(|fields| fields.iter().all(|(k, v)| h[k] == *v))
        });
        // A held entry is this database's only when its password Secret is one this change
        // writes; any other is left as it is, or refused when the attach would change it.
        let held_secret = held_role.and_then(|h| h["passwordSecret"]["name"].as_str());
        let foreign = held_secret.is_some_and(|secret| !ours.contains(secret))
            || (held_role.is_some() && !same && held_secret.is_none());
        if RESERVED_ROLES.contains(&role_name) || owner == Some(role_name) || foreign {
            return Err(format!(
                "attach_refused: the role `{role_name}` is already another's on the shared cluster (`{FOLDER}/{cluster_file}`), and an attached database never takes over another's; name the database otherwise"
            ));
        }
        match held_role {
            None => gap.missing.push(role),
            Some(_) if !same => gap.differing.push(role),
            Some(_) => {}
        }
    }
    Ok(gap)
}

/// The hand step: Ever One never edits the cluster's file.
fn hand_step(cluster: &str, cluster_file: &str, gap: &RoleGap) -> String {
    let entries = |roles: &[Value]| {
        serde_norway::to_string(&Value::Array(roles.to_vec()))
            .unwrap_or_default()
            .trim_end()
            .to_owned()
    };
    let mut out = format!(
        "attach_roles_to_add: the cluster `{cluster}` does not hold the roles this database needs yet, and Ever One never edits `{FOLDER}/{cluster_file}`. By hand, once this change is merged: "
    );
    if !gap.missing.is_empty() {
        let _ = writeln!(
            out,
            "add to its `spec.managed.roles`:\n{}",
            entries(&gap.missing)
        );
    }
    if !gap.differing.is_empty() {
        let _ = writeln!(
            out,
            "{}set these entries, held otherwise there, to:\n{}",
            if gap.missing.is_empty() { "" } else { "and " },
            entries(&gap.differing)
        );
    }
    let secrets: BTreeSet<String> = gap
        .missing
        .iter()
        .chain(&gap.differing)
        .filter_map(|r| r["passwordSecret"]["name"].as_str())
        .map(|s| format!("`{s}`"))
        .collect();
    let _ = write!(
        out,
        "check that none of these roles exists in `{cluster}` outside `spec.managed.roles`, then sync the `{NAMESPACE}` application by hand (manual sync). Each login's password Secret ({}) is the `ExternalSecret` this change writes; the `Database` waits for its owner role until then (spec 035 / H14).",
        secrets.into_iter().collect::<Vec<_>>().join(", ")
    );
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_deploy_api::workload::{ATTACH_ANNOTATION, SECRET_REFS_ANNOTATION, Workload};
    use ever_one_secrets_api::KvLocation;
    use serde_json::{Value, json};

    use super::{Store, changes, cluster_of, files};

    fn location() -> KvLocation {
        KvLocation {
            mount: "kv".into(),
            prefix: "ever-one".into(),
        }
    }

    /// What `Postgres` renders for `shop-db` attached into `pg`, its password kept in `backend`.
    fn attached_in(backend: &str) -> Workload {
        let refs = json!({ "password": { "name": "DB_SHOP_DB_SHOP_APP_A", "pinned": [{ "secret": {
            "backend": backend, "address": "ws1/db_prj1.production.shop-db/_/SHOP_APP_A" } }] } })
        .to_string();
        let roles = json!([
            { "name": "shop_app", "ensure": "present", "login": false },
            { "name": "shop_app_a", "ensure": "present", "login": true, "inRoles": ["shop_app"],
              "connectionLimit": 20, "passwordSecret": { "name": "shop-db-app" } },
            { "name": "shop_app_b", "ensure": "present", "login": false, "inRoles": ["shop_app"],
              "connectionLimit": 20 },
        ]);
        let mut objects = vec![
            json!({ "apiVersion": "v1", "kind": "Secret",
                    "metadata": { "name": "shop-db-app", "annotations": { SECRET_REFS_ANNOTATION: refs } },
                    "type": "kubernetes.io/basic-auth", "stringData": { "username": "shop_app_a" } }),
            json!({ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
                    "metadata": { "name": "pg" }, "spec": { "managed": { "roles": roles } } }),
            json!({ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Database",
                    "metadata": { "name": "shop-db-shop" },
                    "spec": { "name": "shop", "owner": "shop_app", "cluster": { "name": "pg" },
                              "ensure": "present", "databaseReclaimPolicy": "retain" } }),
        ];
        for object in &mut objects {
            object["metadata"]["annotations"][ATTACH_ANNOTATION] = json!("pg");
        }
        Workload {
            cluster_objects: objects,
            ..Workload::default()
        }
    }

    fn attached() -> Workload {
        attached_in("openbao")
    }

    /// The fleet's folder as a test sees it: the cluster's file (with `roles` held), a Database
    /// and a Secret of another app, and that app's spec 021 file.
    fn folder(roles: &Value) -> BTreeMap<String, String> {
        let cluster = format!(
            "apiVersion: postgresql.cnpg.io/v1\nkind: Cluster\nmetadata:\n  name: pg\n  namespace: databases\nspec:\n  instances: 3\n  bootstrap:\n    initdb:\n      database: gauzy\n      owner: gauzy\n  managed:\n    roles: {}\n",
            serde_json::to_string(roles).unwrap()
        );
        BTreeMap::from([
            ("cluster-pg.yaml".to_owned(), cluster),
            (
                "database-teams.yaml".to_owned(),
                "apiVersion: postgresql.cnpg.io/v1\nkind: Database\nmetadata:\n  name: teams\nspec:\n  name: teams\n  owner: teams\n  cluster:\n    name: pg\n---\napiVersion: external-secrets.io/v1\nkind: ExternalSecret\nmetadata:\n  name: teams-password\nspec:\n  target:\n    name: teams-login\n".to_owned(),
            ),
            (
                "database-acme-shop-dev.json".to_owned(),
                r#"{ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Database", "metadata": { "name": "acme-shop-dev" }, "spec": { "name": "acme_shop_dev" } }"#.to_owned(),
            ),
        ])
    }

    fn held_roles() -> Value {
        let mut roles = attached().cluster_objects[1]["spec"]["managed"]["roles"].clone();
        roles
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "gauzy", "ensure": "present", "login": true }));
        roles
    }

    fn run(
        workload: &Workload,
        folder: &BTreeMap<String, String>,
    ) -> Result<super::Change, String> {
        let location = location();
        changes(
            workload,
            folder,
            &Store {
                name: "openbao",
                location: &location,
            },
        )
    }

    /// A-H14-3 (golden): an attached database's files, in the `databases` namespace, naming the
    /// cluster they join: its `Database`, and its login's password Secret as the `ExternalSecret`
    /// that reads the entry the `openbao` backend keeps it in.
    #[test]
    fn an_attached_database_is_its_database_and_external_secret_files() {
        let location = location();
        let files = files(
            &attached(),
            &Store {
                name: "openbao",
                location: &location,
            },
        )
        .unwrap();
        assert_eq!(
            files.keys().collect::<Vec<_>>(),
            [
                "database-shop-db-shop.yaml",
                "externalsecret-shop-db-app.yaml"
            ]
        );
        assert_eq!(
            files["database-shop-db-shop.yaml"],
            "apiVersion: postgresql.cnpg.io/v1\nkind: Database\nmetadata:\n  annotations:\n    one.ever.co/attach-into: pg\n  name: shop-db-shop\n  namespace: databases\nspec:\n  cluster:\n    name: pg\n  databaseReclaimPolicy: retain\n  ensure: present\n  name: shop\n  owner: shop_app\n"
        );
        assert_eq!(
            files["externalsecret-shop-db-app.yaml"],
            "apiVersion: external-secrets.io/v1\nkind: ExternalSecret\nmetadata:\n  annotations:\n    one.ever.co/attach-into: pg\n  name: shop-db-app\n  namespace: databases\nspec:\n  data:\n  - remoteRef:\n      conversionStrategy: Default\n      decodingStrategy: None\n      key: ever-one/ws1/db_prj1.production.shop-db/_/SHOP_APP_A\n      metadataPolicy: None\n      property: value\n    secretKey: password\n  refreshInterval: 1h\n  secretStoreRef:\n    kind: ClusterSecretStore\n    name: openbao\n  target:\n    creationPolicy: Owner\n    deletionPolicy: Retain\n    name: shop-db-app\n    template:\n      data:\n        password: '{{ .password }}'\n        username: shop_app_a\n      metadata:\n        labels:\n          cnpg.io/reload: 'true'\n      type: kubernetes.io/basic-auth\n"
        );
        assert_eq!(cluster_of(&attached()), Some("pg"));
        assert_eq!(cluster_of(&Workload::default()), None);
    }

    /// A password kept anywhere but the `openbao` backend, or not by address, is refused.
    #[test]
    fn a_password_the_store_cannot_read_is_refused() {
        let folder = folder(&held_roles());
        let why = run(&attached_in("ever"), &folder).unwrap_err();
        assert!(
            why.starts_with("attach_secret_store: ") && why.contains("`ever`"),
            "{why}"
        );
        let mut by_name = attached();
        by_name.cluster_objects[0]["metadata"]["annotations"][SECRET_REFS_ANNOTATION] =
            json!(json!({ "password": { "name": "SHOP" } }).to_string());
        assert!(
            run(&by_name, &folder)
                .unwrap_err()
                .contains("names no stored password")
        );
    }

    /// The change is the new files; with the roles held, it names no hand step; once
    /// written, nothing.
    #[test]
    fn with_its_roles_held_only_the_new_files_are_written() {
        let mut folder = folder(&held_roles());
        let change = run(&attached(), &folder).unwrap();
        assert!(change.hand_step.is_none(), "{:?}", change.hand_step);
        assert_eq!(
            change.write.keys().collect::<Vec<_>>(),
            [
                "database-shop-db-shop.yaml",
                "externalsecret-shop-db-app.yaml"
            ]
        );
        folder.extend(change.write);
        let again = run(&attached(), &folder).unwrap();
        assert!(again.write.is_empty() && again.hand_step.is_none());
    }

    /// Roles the cluster lacks, or holds otherwise, do not stop the change (its Secrets are
    /// what the roles name): it is written, naming the hand step (the exact entries, the check,
    /// the manual sync and the Secrets it writes).
    #[test]
    fn roles_the_cluster_lacks_are_the_hand_step_the_change_names() {
        let change = run(&attached(), &folder(&json!([]))).unwrap();
        assert_eq!(change.write.len(), 2);
        let step = change.hand_step.expect("a hand step");
        assert!(step.starts_with("attach_roles_to_add: "), "{step}");
        for part in [
            "`apps/databases/cluster-pg.yaml`",
            "add to its `spec.managed.roles`:\n- ensure: present\n  login: false\n  name: shop_app\n",
            "  passwordSecret:\n    name: shop-db-app\n",
            "manual sync",
            "(`shop-db-app`) is the `ExternalSecret` this change writes",
        ] {
            assert!(step.contains(part), "{part}: {step}");
        }

        let mut otherwise = held_roles();
        otherwise[1]["connectionLimit"] = json!(5);
        let step = run(&attached(), &folder(&otherwise))
            .unwrap()
            .hand_step
            .expect("a hand step");
        assert!(
            step.contains("set these entries, held otherwise there, to:\n- connectionLimit: 20\n"),
            "{step}"
        );
        assert!(!step.contains("add to its"), "{step}");
    }

    /// The shared cluster hosts other apps' databases: a database name the folder declares (a
    /// `Database`, YAML or JSON, or the cluster's `initdb` database), one `PostgreSQL` keeps, or a
    /// Secret name the folder declares is refused, and a file of the same name that Ever One did
    /// not write is never written over.
    #[test]
    fn another_apps_database_or_secret_is_never_taken_over() {
        let folder = folder(&held_roles());
        for (database, file) in [
            ("gauzy", "cluster-pg.yaml"),
            ("teams", "database-teams.yaml"),
            ("acme_shop_dev", "database-acme-shop-dev.json"),
        ] {
            let mut workload = attached();
            workload.cluster_objects[2]["spec"]["name"] = json!(database);
            let why = run(&workload, &folder).unwrap_err();
            assert!(
                why.contains(&format!(
                    "`apps/databases/{file}` already declares `{database}`"
                )),
                "{why}"
            );
        }
        let mut workload = attached();
        workload.cluster_objects[2]["spec"]["name"] = json!("postgres");
        assert!(
            run(&workload, &folder)
                .unwrap_err()
                .contains("keeps for itself")
        );

        let mut workload = attached();
        workload.cluster_objects[0]["metadata"]["name"] = json!("teams-login");
        let why = run(&workload, &folder).unwrap_err();
        assert!(
            why.contains("`apps/databases/database-teams.yaml` already declares `teams-login`"),
            "{why}"
        );

        // A role that is another's: the cluster's `initdb` owner, one the operator keeps, a held
        // entry tied to another login Secret, or a held entry without one that would change.
        let role_taken = |workload: &Workload, roles: &Value| {
            let why = run(workload, &self::folder(roles)).unwrap_err();
            assert!(
                why.starts_with("attach_refused: the role `") && why.contains("already another's"),
                "{why}"
            );
        };
        for taken in ["gauzy", "streaming_replica"] {
            let mut workload = attached();
            workload.cluster_objects[1]["spec"]["managed"]["roles"][0]["name"] = json!(taken);
            role_taken(&workload, &json!([]));
        }
        let mut other_login = held_roles();
        other_login[1]["passwordSecret"]["name"] = json!("gauzy-login");
        role_taken(&attached(), &other_login);
        let mut other_group = held_roles();
        other_group[0]["login"] = json!(true);
        role_taken(&attached(), &other_group);

        let mut foreign = folder.clone();
        foreign.insert(
            "database-shop-db-shop.yaml".to_owned(),
            "kind: Database\nmetadata:\n  name: shop-db-shop\nspec:\n  name: other\n".to_owned(),
        );
        assert!(
            run(&attached(), &foreign)
                .unwrap_err()
                .contains("was not written by Ever One"),
        );
    }

    /// A folder with a `kustomization.yaml`, a folder without the cluster's file, or one
    /// whose file defines another cluster, is refused with the reason.
    #[test]
    fn a_folder_it_cannot_write_is_refused() {
        let mut kustomized = folder(&held_roles());
        kustomized.insert(
            "kustomization.yaml".to_owned(),
            "resources: []\n".to_owned(),
        );
        assert!(
            run(&attached(), &kustomized)
                .unwrap_err()
                .starts_with("attach_kustomized: ")
        );
        let mut bare = folder(&held_roles());
        bare.remove("cluster-pg.yaml");
        assert!(
            run(&attached(), &bare)
                .unwrap_err()
                .contains("has no `cluster-pg.yaml`")
        );
        let mut renamed = folder(&held_roles());
        let text = renamed["cluster-pg.yaml"].replace("name: pg", "name: other");
        renamed.insert("cluster-pg.yaml".to_owned(), text);
        assert!(
            run(&attached(), &renamed)
                .unwrap_err()
                .contains("defines no `Cluster` named `pg`")
        );
    }
}
