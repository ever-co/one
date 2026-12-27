//! App manifest schema version 2 (spec 022 / H01 decisions 18–19) and its mapping to resources.
//!
//! **Version 1 is untouched.** A version 1 document is checked, typed and rendered exactly as
//! before ([`crate::validate::check_manifest`], [`crate::render`]); [`check_any`] only dispatches
//! on `schema_version`. Version 2 is a strict superset of version 1 (every version 1 document is
//! valid against the version 2 schema, a test proves it): images from any registry, process
//! groups, volumes, jobs, databases of any engine, placement hints, values for custom
//! environments, catalog templates.
//!
//! **Import.** [`declare`] maps a document onto the resources of a project, per environment:
//! `dev` → `development`, `stage` → `staging`, `prod` → `production`, and a custom environment
//! named in `env` → itself. Per environment: one `app` resource per process group (default: the
//! manifest's id), one `volume` per volume, one `job` per job, one `database` per database (and
//! one for version 1's `database`). Every resource carries the system labels `ever.manifest`
//! (the manifest's id), `ever.manifest-part` and `ever.manifest-order`, and an `app` resource
//! keeps, under `spec.manifest`, the parts of the document its own fields do not hold, so
//! [`export`] writes the same document back (decision 19's round trip), with each environment's
//! current replica counts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use ever_one_resources_api::labels::Labels;
use ever_one_resources_api::manifests::{
    Declaration, DeclaredResource, ExistingResource, MANIFEST_LABEL, ManifestFormat,
};
use serde_json::{Map, Value, json};

use crate::manifest::AppManifest;
use crate::schema::{Problem, Schema, child};

/// The version 2 schema, as committed (`specs/022-resource-model/contracts/` holds the same
/// bytes).
pub const SCHEMA_V2_JSON: &str = include_str!("../schema/ever-app.v2.schema.json");

/// The version 2 schema, compiled once.
///
/// # Errors
/// The committed schema does not compile (a build defect a unit test catches first).
pub fn v2_schema() -> Result<&'static Schema, &'static str> {
    static SCHEMA: OnceLock<Result<Schema, String>> = OnceLock::new();
    SCHEMA
        .get_or_init(|| {
            let root: Value = serde_json::from_str(SCHEMA_V2_JSON).map_err(|e| e.to_string())?;
            Schema::compile(root)
        })
        .as_ref()
        .map_err(String::as_str)
}

/// A checked manifest of either version.
#[derive(Debug, Clone)]
pub enum Checked {
    /// Version 1, typed (the `GitOps` render takes it).
    V1(Box<AppManifest>),
    /// Version 2, as JSON.
    V2(Value),
}

/// Checks a document of either version: version 1 through the version 1 path, unchanged;
/// version 2 against the version 2 schema and its cross-checks.
///
/// # Errors
/// Every problem found, each with its pointer.
pub fn check_any(doc: &Value) -> Result<Checked, Vec<Problem>> {
    match doc.get("schema_version").and_then(Value::as_u64) {
        Some(2) => check_v2(doc).map(|()| Checked::V2(doc.clone())),
        _ => crate::validate::check_manifest(doc).map(|m| Checked::V1(Box::new(m))),
    }
}

/// The custom environment keys of `env` (not `all`, `dev`, `stage`, `prod`).
fn custom_keys(doc: &Value) -> Vec<String> {
    doc.get("env")
        .and_then(Value::as_object)
        .map(|env| {
            env.keys()
                .filter(|k| !["all", "dev", "stage", "prod"].contains(&k.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn array<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
}

/// Version 2's cross-checks: what one field says about another.
#[allow(clippy::too_many_lines, reason = "one cross-check after another")]
fn check_v2(doc: &Value) -> Result<(), Vec<Problem>> {
    let schema = v2_schema().map_err(|e| vec![Problem::new("", e)])?;
    let mut problems = schema.validate(doc);
    if !problems.is_empty() {
        return Err(problems);
    }
    let images: BTreeSet<&str> = doc
        .get("images")
        .and_then(Value::as_object)
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();
    let volumes: BTreeSet<&str> = array(doc, "volumes")
        .iter()
        .filter_map(|v| str_of(v, "name"))
        .collect();
    if array(doc, "modes")
        .iter()
        .any(|m| m.as_str() == Some("per_tenant"))
    {
        problems.push(Problem::new(
            "/modes",
            "per_tenant apps arrive with spec H20; until then an app is global",
        ));
    }
    let mut processes = BTreeSet::new();
    for (i, p) in array(doc, "processes").iter().enumerate() {
        let at = format!("/processes/{i}");
        let name = str_of(p, "name").unwrap_or_default();
        if !processes.insert(name) {
            problems.push(Problem::new(
                format!("{at}/name"),
                format!("`{name}` is listed twice"),
            ));
        }
        let image = str_of(p, "image").unwrap_or_default();
        if !images.contains(image) {
            problems.push(Problem::new(
                format!("{at}/image"),
                format!("no image role `{image}`"),
            ));
        }
        for (m, mount) in array(p, "volumes").iter().enumerate() {
            let volume = str_of(mount, "volume").unwrap_or_default();
            if !volumes.contains(volume) {
                problems.push(Problem::new(
                    format!("{at}/volumes/{m}/volume"),
                    format!("no volume `{volume}`"),
                ));
            }
        }
    }
    for (i, r) in array(doc, "routes").iter().enumerate() {
        let process = str_of(r, "process").unwrap_or_default();
        let Some(p) = array(doc, "processes")
            .iter()
            .find(|p| str_of(p, "name") == Some(process))
        else {
            problems.push(Problem::new(
                format!("/routes/{i}/process"),
                format!("no process `{process}`"),
            ));
            continue;
        };
        let port = str_of(r, "port").unwrap_or_default();
        if !array(p, "ports")
            .iter()
            .any(|x| str_of(x, "name") == Some(port))
        {
            problems.push(Problem::new(
                format!("/routes/{i}/port"),
                format!("process `{process}` has no port `{port}`"),
            ));
        }
    }
    for (i, j) in array(doc, "jobs").iter().enumerate() {
        let image = str_of(j, "image").unwrap_or_default();
        if !images.contains(image) {
            problems.push(Problem::new(
                format!("/jobs/{i}/image"),
                format!("no image role `{image}`"),
            ));
        }
    }
    for key in custom_keys(doc) {
        if !ever_one_resources_api::model::valid_custom_environment(&key)
            || ["staging"].contains(&key.as_str())
        {
            problems.push(Problem::new(
                child("/env", &key),
                "a custom environment's name matches [a-z][a-z0-9-]{0,30}, is not a built-in \
                 name, and is not `staging` (that is `stage`)",
            ));
        }
    }
    // Configuration is not a secret store (decision 15: values are non-secret, secrets go by
    // name): the version 1 rule, over every environment's values and every process's own.
    let mut config: Vec<(String, &str, &str)> = Vec::new();
    if let Some(env) = doc.get("env").and_then(Value::as_object) {
        for (key, values) in env {
            for (name, value) in values.as_object().into_iter().flatten() {
                config.push((
                    child(&child("/env", key), name),
                    name,
                    value.as_str().unwrap_or_default(),
                ));
            }
        }
    }
    for (i, p) in array(doc, "processes").iter().enumerate() {
        for (name, value) in p
            .get("env")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            config.push((
                child(&format!("/processes/{i}/env"), name),
                name,
                value.as_str().unwrap_or_default(),
            ));
        }
    }
    for (at, name, value) in config {
        if let Some(why) = crate::validate::secret_config(name, value) {
            problems.push(Problem::new(at, why));
        }
    }
    // And version 1's command-line rule: no secret given inline to a process's `command` or
    // `args`, or to a job's `command` (anyone who can read the resource or its release reads its
    // arguments). The messages never quote the value.
    let argv = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    for (part, fields) in [
        ("processes", &["command", "args"][..]),
        ("jobs", &["command"][..]),
    ] {
        for (i, item) in array(doc, part).iter().enumerate() {
            for field in fields {
                if let Some(list) = item.get(*field) {
                    crate::validate::check_argv(
                        &format!("/{part}/{i}/{field}"),
                        &argv(list),
                        &mut problems,
                    );
                }
            }
        }
    }
    // Every resource of one environment has its own name.
    let mut names = BTreeMap::new();
    for (g, _) in groups(doc) {
        names.entry(g).or_insert("/processes");
    }
    for (part, pointer) in [
        ("volumes", "/volumes"),
        ("jobs", "/jobs"),
        ("databases", "/databases"),
    ] {
        for (i, v) in array(doc, part).iter().enumerate() {
            let name = str_of(v, "name").unwrap_or_default().to_owned();
            if names.insert(name.clone(), pointer).is_some() {
                problems.push(Problem::new(
                    format!("{pointer}/{i}/name"),
                    format!("`{name}` is the name of another resource of the app"),
                ));
            }
        }
    }
    if doc.get("database").is_some() && names.contains_key(V1_DATABASE) {
        problems.push(Problem::new(
            "/database",
            format!("`{V1_DATABASE}` is the name of another resource of the app"),
        ));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The resource name of version 1's single `database`.
const V1_DATABASE: &str = "database";

/// The manifest environments and the project environments they map to.
const BUILT_INS: [(&str, &str); 3] = [
    ("dev", "development"),
    ("stage", "staging"),
    ("prod", "production"),
];

/// Every `(manifest key, project environment)` the document addresses.
fn environments(doc: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = BUILT_INS
        .iter()
        .map(|(k, e)| ((*k).to_owned(), (*e).to_owned()))
        .collect();
    out.extend(custom_keys(doc).into_iter().map(|k| (k.clone(), k)));
    out
}

/// The process groups, in the order their first process appears, with each process's index.
fn groups(doc: &Value) -> Vec<(String, Vec<usize>)> {
    let id = str_of(doc, "id").unwrap_or_default();
    let mut out: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, p) in array(doc, "processes").iter().enumerate() {
        let g = str_of(p, "group").unwrap_or(id).to_owned();
        match out.iter_mut().find(|(name, _)| *name == g) {
            Some((_, members)) => members.push(i),
            None => out.push((g, vec![i])),
        }
    }
    out
}

/// The image tag of a manifest environment: its own key, `prod` for a custom one.
fn tag_of(key: &str) -> &str {
    if ["dev", "stage", "prod"].contains(&key) {
        key
    } else {
        "prod"
    }
}

/// The repository of an image role (a string, or `{repository, …}`).
fn repository(doc: &Value, role: &str) -> Option<String> {
    let image = doc.get("images")?.get(role)?;
    image
        .as_str()
        .or_else(|| str_of(image, "repository"))
        .map(str::to_owned)
}

/// A CPU quantity in thousandths of a core (`250m`, `1`, `0.5`).
fn cpu_millis(q: &str) -> u64 {
    if let Some(m) = q.strip_suffix('m') {
        return m.parse().unwrap_or(0);
    }
    q.parse::<f64>()
        .map_or(0, |cores| whole((cores * 1000.0).round()))
}

/// A non-negative, finite float as a whole number (0 otherwise). Quantities are at most 20
/// characters, so the cast cannot overflow.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "checked finite and non-negative; quantities are short"
)]
fn whole(v: f64) -> u64 {
    if v.is_finite() && v >= 0.0 {
        v as u64
    } else {
        0
    }
}

/// A memory quantity in MiB (`256Mi`, `1Gi`, `512M`).
fn memory_mib(q: &str) -> u64 {
    let units: [(&str, f64); 8] = [
        ("Ki", 1.0 / 1024.0),
        ("Mi", 1.0),
        ("Gi", 1024.0),
        ("Ti", 1024.0 * 1024.0),
        ("k", 1000.0 / 1_048_576.0),
        ("M", 1_000_000.0 / 1_048_576.0),
        ("G", 1_000_000_000.0 / 1_048_576.0),
        ("T", 1_000_000_000_000.0 / 1_048_576.0),
    ];
    for (suffix, factor) in units {
        if let Some(n) = q.strip_suffix(suffix) {
            return n.parse::<f64>().map_or(0, |v| whole((v * factor).ceil()));
        }
    }
    // Plain bytes.
    q.parse::<u64>().map_or(0, |b| b.div_ceil(1_048_576))
}

/// A body limit (`10m`, `512k`) in bytes.
fn body_bytes(limit: &str) -> Option<u64> {
    let (n, unit) = limit.split_at(limit.len().checked_sub(1)?);
    let n: u64 = n.parse().ok()?;
    match unit {
        "k" => n.checked_mul(1024),
        "m" => n.checked_mul(1024 * 1024),
        _ => None,
    }
}

fn labels(manifest: &str, part: &str, order: usize) -> Labels {
    let mut l = Labels::new();
    l.insert(MANIFEST_LABEL.to_owned(), manifest.to_owned());
    l.insert("ever.manifest-part".to_owned(), part.to_owned());
    l.insert("ever.manifest-order".to_owned(), order.to_string());
    l
}

/// The parts of the document an app resource of the default group keeps (what no resource
/// field holds).
const RESOURCE_PARTS: [&str; 6] = [
    "processes",
    "routes",
    "volumes",
    "jobs",
    "databases",
    "schema_version",
];

/// One `app` resource's spec in one environment.
#[allow(
    clippy::too_many_lines,
    reason = "one field of the app kind after another"
)]
fn app_spec(doc: &Value, key: &str, group: &str, members: &[usize], first: bool) -> Value {
    let processes = array(doc, "processes");
    let health = doc.get("health");
    let mut specs = Vec::new();
    for &i in members {
        let p = &processes[i];
        let role = str_of(p, "image").unwrap_or_default();
        let image = repository(doc, role).map(|r| format!("{r}:{}", tag_of(key)));
        let replicas = p
            .get("replicas")
            .and_then(|r| r.get(key).or_else(|| r.get("prod")))
            .cloned()
            .unwrap_or(json!(1));
        let limits = p.get("resources").and_then(|r| r.get("limits"));
        let mut spec = Map::new();
        spec.insert("name".into(), p["name"].clone());
        if let Some(image) = image {
            spec.insert("image".into(), Value::from(image));
        }
        for field in ["command", "args"] {
            if let Some(v) = p
                .get(field)
                .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            {
                spec.insert(field.into(), v.clone());
            }
        }
        let ports: Vec<Value> = array(p, "ports")
            .iter()
            .map(|x| json!({ "name": x["name"], "port": x["port"] }))
            .collect();
        if !ports.is_empty() {
            spec.insert("ports".into(), Value::Array(ports.clone()));
        }
        spec.insert("replicas".into(), replicas);
        if let Some(cpu) = limits.and_then(|l| str_of(l, "cpu")) {
            spec.insert("cpu_millis".into(), json!(cpu_millis(cpu)));
        }
        if let Some(memory) = limits.and_then(|l| str_of(l, "memory")) {
            spec.insert("memory_mib".into(), json!(memory_mib(memory)));
        }
        if let Some(env) = p
            .get("env")
            .filter(|e| e.as_object().is_some_and(|m| !m.is_empty()))
        {
            spec.insert("env".into(), env.clone());
        }
        if !ports.is_empty() {
            let own = p.get("probes");
            let path = |which: &str| {
                own.and_then(|o| str_of(o, which))
                    .or_else(|| health.and_then(|h| str_of(h, which)))
                    .map(str::to_owned)
            };
            let mut probes = Map::new();
            if let Some(port) = own.and_then(|o| str_of(o, "port")) {
                probes.insert("port".into(), Value::from(port));
            }
            for which in ["liveness", "readiness", "startup"] {
                if let Some(p) = path(which) {
                    probes.insert(which.into(), Value::from(p));
                }
            }
            if !probes.is_empty() {
                spec.insert("probes".into(), Value::Object(probes));
            }
        }
        let mounts = array(p, "volumes");
        if !mounts.is_empty() {
            spec.insert("mounts".into(), Value::Array(mounts.to_vec()));
        }
        if let Some(grace) = p.get("termination_grace_seconds") {
            spec.insert("termination_grace_seconds".into(), grace.clone());
        }
        if p.get("singleton").and_then(Value::as_bool) == Some(true) {
            spec.insert("singleton".into(), Value::Bool(true));
        }
        // Spec 037 / H16 decision 16: where the node reads the process's own metrics.
        if let Some(metrics) = p.get("metrics").filter(|m| m.is_object()) {
            spec.insert("metrics".into(), metrics.clone());
        }
        specs.push(Value::Object(spec));
    }
    let names: BTreeSet<&str> = members
        .iter()
        .filter_map(|&i| str_of(&processes[i], "name"))
        .collect();
    let mut route_specs = Vec::new();
    let mut route_indices = Vec::new();
    for (i, r) in array(doc, "routes").iter().enumerate() {
        if !names.contains(str_of(r, "process").unwrap_or_default()) {
            continue;
        }
        route_indices.push(i);
        let host = r.get("host").and_then(|h| str_of(h, key));
        if r.get("planned") == Some(&Value::Bool(true)) || host.is_none() {
            continue;
        }
        let mut spec = Map::new();
        for field in ["name", "process", "port", "path"] {
            spec.insert(field.into(), r[field].clone());
        }
        spec.insert("hosts".into(), json!([host]));
        if r.get("sse") == Some(&Value::Bool(true)) {
            spec.insert("sse".into(), Value::Bool(true));
        }
        if let Some(bytes) = str_of(r, "body_limit").and_then(body_bytes) {
            spec.insert("body_limit".into(), json!(bytes));
        }
        route_specs.push(Value::Object(spec));
    }
    let mounted: BTreeSet<&str> = members
        .iter()
        .flat_map(|&i| array(&processes[i], "volumes"))
        .filter_map(|m| str_of(m, "volume"))
        .collect();
    let volumes: Vec<Value> = mounted
        .iter()
        .map(|v| json!({ "name": v, "resource": v }))
        .collect();
    let mut env: Map<String, Value> = Map::new();
    if let Some(all) = doc
        .get("env")
        .and_then(|e| e.get("all"))
        .and_then(Value::as_object)
    {
        env.extend(all.clone());
    }
    if let Some(own) = doc
        .get("env")
        .and_then(|e| e.get(key))
        .and_then(Value::as_object)
    {
        env.extend(own.clone());
    }
    let secrets: Map<String, Value> = doc
        .get("secrets")
        .map(|s| array(s, "keys"))
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(|k| (k.to_owned(), Value::from(k)))
        .collect();
    let mut spec = Map::new();
    spec.insert("processes".into(), Value::Array(specs));
    if !route_specs.is_empty() {
        spec.insert("routes".into(), Value::Array(route_specs));
    }
    if !volumes.is_empty() {
        spec.insert("volumes".into(), Value::Array(volumes));
    }
    if !env.is_empty() {
        spec.insert("env".into(), Value::Object(env));
    }
    if !secrets.is_empty() {
        spec.insert("secrets".into(), Value::Object(secrets));
    }
    if let Some(database) = doc.get("database") {
        let key_name = str_of(database, "url_key").unwrap_or("DATABASE_URL");
        spec.insert(
            "refs".into(),
            json!({ key_name: format!("{V1_DATABASE}.url") }),
        );
    }
    let pull = members
        .iter()
        .filter_map(|&i| str_of(&processes[i], "image"))
        .find_map(|role| doc.get("images")?.get(role)?.get("pull_secret").cloned());
    if let Some(pull) = pull {
        spec.insert("pull_secret".into(), pull);
    }
    // What the resource's own fields do not hold, for the export.
    let mut kept = Map::new();
    kept.insert(
        "processes".into(),
        Value::Array(
            members
                .iter()
                .map(|&i| json!({ "index": i, "process": processes[i] }))
                .collect(),
        ),
    );
    kept.insert(
        "routes".into(),
        Value::Array(
            route_indices
                .iter()
                .map(|&i| json!({ "index": i, "route": array(doc, "routes")[i] }))
                .collect(),
        ),
    );
    if first {
        let top: Map<String, Value> = doc
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(k, _)| !RESOURCE_PARTS.contains(&k.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        kept.insert("top".into(), Value::Object(top));
    }
    spec.insert(
        "manifest".into(),
        json!({ "id": doc["id"], "group": group, "kept": kept }),
    );
    Value::Object(spec)
}

/// The resources a checked document declares.
///
/// # Errors
/// The document's problems (it is checked first).
pub fn declare(doc: &Value) -> Result<Declaration, Vec<Problem>> {
    let doc = match check_any(doc)? {
        Checked::V1(_) => doc.clone(),
        Checked::V2(v) => v,
    };
    let id = str_of(&doc, "id").unwrap_or_default().to_owned();
    let mut resources = Vec::new();
    let envs = environments(&doc);
    for (key, environment) in &envs {
        for (order, (group, members)) in groups(&doc).iter().enumerate() {
            resources.push(DeclaredResource {
                environment: environment.clone(),
                kind: "app".into(),
                name: group.clone(),
                spec: app_spec(&doc, key, group, members, order == 0),
                labels: labels(&id, "group", order),
            });
        }
        for (order, v) in array(&doc, "volumes").iter().enumerate() {
            let mut spec = Map::new();
            if let Some(size) = v.get("size_mib") {
                spec.insert("size_mib".into(), size.clone());
            }
            resources.push(DeclaredResource {
                environment: environment.clone(),
                kind: "volume".into(),
                name: str_of(v, "name").unwrap_or_default().to_owned(),
                spec: Value::Object(spec),
                labels: labels(&id, "volume", order),
            });
        }
        for (order, j) in array(&doc, "jobs").iter().enumerate() {
            let role = str_of(j, "image").unwrap_or_default();
            let mut spec = Map::new();
            if let Some(repo) = repository(&doc, role) {
                spec.insert(
                    "image".into(),
                    Value::from(format!("{repo}:{}", tag_of(key))),
                );
            }
            spec.insert("command".into(), j["command"].clone());
            if let Some(schedule) = j.get("schedule") {
                spec.insert("schedule".into(), schedule.clone());
            }
            let mut l = labels(&id, "job", order);
            l.insert("ever.image-role".into(), role.to_owned());
            resources.push(DeclaredResource {
                environment: environment.clone(),
                kind: "job".into(),
                name: str_of(j, "name").unwrap_or_default().to_owned(),
                spec: Value::Object(spec),
                labels: l,
            });
        }
        for (order, d) in array(&doc, "databases").iter().enumerate() {
            let mut spec = Map::new();
            for field in ["engine", "version", "size_mib"] {
                if let Some(v) = d.get(field) {
                    spec.insert(field.into(), v.clone());
                }
            }
            resources.push(DeclaredResource {
                environment: environment.clone(),
                kind: "database".into(),
                name: str_of(d, "name").unwrap_or_default().to_owned(),
                spec: Value::Object(spec),
                labels: labels(&id, "database", order),
            });
        }
        if let Some(database) = doc.get("database") {
            let name = database
                .get("name")
                .and_then(|n| n.get(tag_of(key)))
                .cloned();
            let mut spec = json!({ "engine": "postgres" });
            if let (Value::Object(map), Some(name)) = (&mut spec, name) {
                map.insert("database".into(), name);
            }
            resources.push(DeclaredResource {
                environment: environment.clone(),
                kind: "database".into(),
                name: V1_DATABASE.into(),
                spec,
                labels: labels(&id, "v1-database", 0),
            });
        }
    }
    Ok(Declaration {
        manifest: id,
        environments: envs.into_iter().map(|(_, e)| e).collect(),
        resources,
        notes: Vec::new(),
    })
}

fn order_of(r: &ExistingResource) -> usize {
    r.labels
        .get("ever.manifest-order")
        .and_then(|o| o.parse().ok())
        .unwrap_or(usize::MAX)
}

fn key_of(environment: &str) -> String {
    BUILT_INS
        .iter()
        .find(|(_, e)| *e == environment)
        .map_or_else(|| environment.to_owned(), |(k, _)| (*k).to_owned())
}

/// The version 2 document the resources of one imported manifest describe: the document as
/// imported, with every environment's current replica counts.
#[allow(clippy::too_many_lines, reason = "each part of the document in turn")]
fn reassemble(id: &str, resources: &[&ExistingResource]) -> Result<Value, Vec<Problem>> {
    let mut apps: Vec<&&ExistingResource> = resources.iter().filter(|r| r.kind == "app").collect();
    apps.sort_by_key(|r| (order_of(r), r.environment != "production"));
    let top = apps
        .iter()
        .find_map(|r| r.spec.get("manifest")?.get("kept")?.get("top").cloned())
        .ok_or_else(|| {
            vec![Problem::new(
                "",
                format!("no resource of manifest `{id}` keeps its document"),
            )]
        })?;
    let mut doc = match top {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    doc.insert("schema_version".into(), json!(2));
    // Processes and routes, in their original order, from one environment's resources (each
    // keeps the same), then each environment's live replica counts.
    let mut processes: BTreeMap<u64, Value> = BTreeMap::new();
    let mut routes: BTreeMap<u64, Value> = BTreeMap::new();
    for app in &apps {
        let Some(kept) = app.spec.get("manifest").and_then(|m| m.get("kept")) else {
            continue;
        };
        for entry in array(kept, "processes") {
            if let (Some(i), Some(p)) = (entry["index"].as_u64(), entry.get("process")) {
                processes.entry(i).or_insert_with(|| p.clone());
            }
        }
        for entry in array(kept, "routes") {
            if let (Some(i), Some(r)) = (entry["index"].as_u64(), entry.get("route")) {
                routes.entry(i).or_insert_with(|| r.clone());
            }
        }
    }
    for app in &apps {
        let key = key_of(&app.environment);
        if !["dev", "stage", "prod"].contains(&key.as_str()) {
            continue;
        }
        for live in array(&app.spec, "processes") {
            let Some(name) = str_of(live, "name") else {
                continue;
            };
            if let Some(p) = processes
                .values_mut()
                .find(|p| str_of(p, "name") == Some(name))
                && let (Some(replicas), Some(n)) = (p.get_mut("replicas"), live.get("replicas"))
                && let Value::Object(map) = replicas
            {
                map.insert(key.clone(), n.clone());
            }
        }
    }
    doc.insert(
        "processes".into(),
        Value::Array(processes.into_values().collect()),
    );
    if !routes.is_empty() {
        doc.insert(
            "routes".into(),
            Value::Array(routes.into_values().collect()),
        );
    }
    // One environment's volumes, jobs and databases (each declares the same), in order.
    let first_env = apps
        .first()
        .map(|a| a.environment.clone())
        .unwrap_or_default();
    let part = |kind: &str, label: &str, entry: &dyn Fn(&ExistingResource) -> Value| {
        let mut found: Vec<&&ExistingResource> = resources
            .iter()
            .filter(|r| {
                r.kind == kind
                    && r.environment == first_env
                    && r.labels.get("ever.manifest-part").map(String::as_str) == Some(label)
            })
            .collect();
        found.sort_by_key(|r| order_of(r));
        found.into_iter().map(|r| entry(r)).collect::<Vec<Value>>()
    };
    let volumes = part("volume", "volume", &|r| {
        let mut v = json!({ "name": r.name });
        if let Some(size) = r.spec.get("size_mib") {
            v["size_mib"] = size.clone();
        }
        v
    });
    let jobs = part("job", "job", &|r| {
        let mut j = json!({
            "name": r.name,
            "image": r.labels.get("ever.image-role").cloned().unwrap_or_default(),
            "command": r.spec.get("command").cloned().unwrap_or(json!([])),
        });
        if let Some(schedule) = r.spec.get("schedule") {
            j["schedule"] = schedule.clone();
        }
        j
    });
    let databases = part("database", "database", &|r| {
        let mut d = json!({ "name": r.name });
        for field in ["engine", "version", "size_mib"] {
            if let Some(v) = r.spec.get(field) {
                d[field] = v.clone();
            }
        }
        d
    });
    for (key, list) in [
        ("volumes", volumes),
        ("jobs", jobs),
        ("databases", databases),
    ] {
        if !list.is_empty() {
            doc.insert(key.into(), Value::Array(list));
        }
    }
    Ok(Value::Object(doc))
}

/// A document for resources that were not imported from a manifest: one process group per `app`
/// resource, with its environment's values; volumes, jobs and databases as they are.
fn synthesize(project: &str, resources: &[&ExistingResource]) -> Value {
    let mut images = Map::new();
    let mut processes = Vec::new();
    let mut volumes = Vec::new();
    let mut jobs = Vec::new();
    let mut databases = Vec::new();
    // One environment describes the app (production when there is one).
    let env = if resources.iter().any(|r| r.environment == "production") {
        "production".to_owned()
    } else {
        resources
            .first()
            .map(|r| r.environment.clone())
            .unwrap_or_default()
    };
    for r in resources.iter().filter(|r| r.environment == env) {
        match r.kind.as_str() {
            "app" => {
                for p in array(&r.spec, "processes") {
                    let name = str_of(p, "name").unwrap_or_default();
                    let role = format!("{}-{name}", r.name)
                        .chars()
                        .take(15)
                        .collect::<String>();
                    let image = str_of(p, "image")
                        .or_else(|| str_of(&r.spec, "image"))
                        .unwrap_or_default();
                    let repo = image.split('@').next().unwrap_or_default();
                    let repo = match repo.rsplit_once(':') {
                        Some((r, tag)) if !tag.contains('/') => r,
                        _ => repo,
                    };
                    images.insert(role.clone(), Value::from(repo));
                    let n = p.get("replicas").cloned().unwrap_or(json!(1));
                    processes.push(json!({
                        "name": name, "group": r.name, "image": role,
                        "replicas": { "dev": n, "stage": n, "prod": n },
                        "resources": { "requests": { "cpu": "100m", "memory": "128Mi" },
                                       "limits": { "cpu": format!("{}m", p.get("cpu_millis").and_then(Value::as_u64).unwrap_or(1000)),
                                                   "memory": format!("{}Mi", p.get("memory_mib").and_then(Value::as_u64).unwrap_or(512)) } },
                        "ports": p.get("ports").cloned().unwrap_or(json!([])),
                    }));
                }
            }
            "volume" => {
                let mut v = json!({ "name": r.name });
                if let Some(size) = r.spec.get("size_mib") {
                    v["size_mib"] = size.clone();
                }
                volumes.push(v);
            }
            "job" => jobs.push(json!({ "name": r.name, "command": r.spec.get("command") })),
            "database" => databases.push(json!({ "name": r.name, "engine": r.spec.get("engine") })),
            _ => {}
        }
    }
    let mut doc = json!({ "schema_version": 2, "id": project, "processes": processes });
    if !images.is_empty() {
        doc["images"] = Value::Object(images);
    }
    for (key, list) in [
        ("volumes", volumes),
        ("jobs", jobs),
        ("databases", databases),
    ] {
        if !list.is_empty() {
            doc[key] = Value::Array(list);
        }
    }
    doc
}

/// The document `resources` describe.
///
/// # Errors
/// Several imported manifests and none named, or a named one that is not there.
pub fn export(
    project: &str,
    manifest: Option<&str>,
    resources: &[ExistingResource],
) -> Result<Value, Vec<Problem>> {
    let ids: BTreeSet<&str> = resources
        .iter()
        .filter_map(|r| r.labels.get(MANIFEST_LABEL).map(String::as_str))
        .collect();
    let chosen = match (manifest, ids.len()) {
        (Some(m), _) if ids.contains(m) => Some(m.to_owned()),
        (Some(m), _) => {
            return Err(vec![Problem::new(
                "",
                format!("no resource of the project was imported from manifest `{m}`"),
            )]);
        }
        (None, 0) => None,
        (None, 1) => ids.iter().next().map(|s| (*s).to_owned()),
        (None, _) => {
            return Err(vec![Problem::new(
                "",
                format!(
                    "the project's resources come from several manifests ({}): name one",
                    ids.iter().copied().collect::<Vec<_>>().join(", ")
                ),
            )]);
        }
    };
    match chosen {
        Some(id) => {
            let mine: Vec<&ExistingResource> = resources
                .iter()
                .filter(|r| r.labels.get(MANIFEST_LABEL).map(String::as_str) == Some(id.as_str()))
                .collect();
            reassemble(&id, &mine)
        }
        None => Ok(synthesize(project, &resources.iter().collect::<Vec<_>>())),
    }
}

/// The App manifest as a [`ManifestFormat`].
#[derive(Debug, Default)]
pub struct AppFormat;

impl ManifestFormat for AppFormat {
    fn id(&self) -> &'static str {
        "ever-app"
    }

    fn accepts(&self, doc: &Value) -> bool {
        matches!(
            doc.get("schema_version").and_then(Value::as_u64),
            Some(1 | 2)
        ) && doc.get("processes").is_some_and(Value::is_array)
    }

    fn declare(&self, doc: &Value) -> Result<Declaration, Vec<Problem>> {
        declare(doc)
    }

    fn export(
        &self,
        project: &str,
        manifest: Option<&str>,
        resources: &[ExistingResource],
    ) -> Result<Value, Vec<Problem>> {
        export(project, manifest, resources)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_resources_api::manifests::ExistingResource;
    use serde_json::{Value, json};

    use super::{Checked, SCHEMA_V2_JSON, check_any, declare, export, v2_schema};

    fn repo(path: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join(path)
    }

    #[test]
    fn the_v2_schema_compiles_and_is_the_spec_contract() {
        v2_schema().expect("the v2 schema compiles");
        let spec = repo("specs/022-resource-model/contracts/ever-app.v2.schema.json");
        let text = std::fs::read_to_string(&spec).expect("the spec's v2 schema");
        assert_eq!(
            text.replace("\r\n", "\n"),
            SCHEMA_V2_JSON.replace("\r\n", "\n"),
            "copy crates/plugins/apps/schema/ever-app.v2.schema.json to {}",
            spec.display()
        );
    }

    /// Decision 18: v2 is a strict superset of v1. Every v1 document the repository holds is a
    /// valid v2 document, and the v1 path still refuses what only v2 allows.
    #[test]
    fn every_v1_document_is_a_v2_document() {
        let v2 = v2_schema().unwrap();
        let mut checked = 0;
        for dir in ["examples/apps", "crates/plugins/apps/fixtures/v2"] {
            for entry in std::fs::read_dir(repo(dir)).unwrap().flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                let doc: Value =
                    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                if doc["schema_version"] == 1 {
                    let problems = v2.validate(&doc);
                    assert!(problems.is_empty(), "{}: {problems:?}", path.display());
                    checked += 1;
                }
            }
        }
        assert!(checked >= 1, "read the v1 examples");
        // The v1 path does not read v2 fields: it refuses them.
        let mut shop: Value = serde_json::from_str(
            &std::fs::read_to_string(repo("examples/apps/acme-shop.app.json")).unwrap(),
        )
        .unwrap();
        shop["volumes"] = json!([{ "name": "data" }]);
        assert!(crate::validate::check_manifest(&shop).is_err());
        shop["schema_version"] = json!(2);
        assert!(
            matches!(check_any(&shop), Ok(Checked::V2(_))),
            "{:?}",
            check_any(&shop).err()
        );
    }

    /// Spec 026 / H05 decision 14: `singleton` on a manifest process reaches its app resource's
    /// process, and only that one.
    #[test]
    fn a_singleton_process_reaches_its_resource() {
        let mut doc: Value = serde_json::from_str(
            &std::fs::read_to_string(repo("crates/plugins/apps/fixtures/v2/shop.app.json"))
                .unwrap(),
        )
        .unwrap();
        let queue = doc["processes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["name"] == "queue")
            .unwrap();
        queue["singleton"] = Value::Bool(true);
        let decl = declare(&doc).unwrap_or_else(|p| panic!("{p:?}"));
        let singletons: Vec<String> = decl
            .resources
            .iter()
            .filter(|r| r.environment == "production" && r.kind == "app")
            .flat_map(|r| r.spec["processes"].as_array().cloned().unwrap_or_default())
            .filter(|p| p["singleton"] == true)
            .filter_map(|p| p["name"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(singletons, ["queue"]);
    }

    /// Spec 037 / H16 decision 16: `metrics` on a manifest process reaches its app resource's
    /// process.
    #[test]
    fn a_processs_metrics_reach_its_resource() {
        let mut doc: Value = serde_json::from_str(
            &std::fs::read_to_string(repo("crates/plugins/apps/fixtures/v2/shop.app.json"))
                .unwrap(),
        )
        .unwrap();
        let queue = doc["processes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["name"] == "queue")
            .unwrap();
        queue["metrics"] = serde_json::json!({ "port": 9100 });
        assert!(
            matches!(check_any(&doc), Ok(Checked::V2(_))),
            "{:?}",
            check_any(&doc).err()
        );
        let decl = declare(&doc).unwrap_or_else(|p| panic!("{p:?}"));
        let with: Vec<(String, Value)> = decl
            .resources
            .iter()
            .filter(|r| r.environment == "production" && r.kind == "app")
            .flat_map(|r| r.spec["processes"].as_array().cloned().unwrap_or_default())
            .filter(|p| p.get("metrics").is_some())
            .filter_map(|p| Some((p["name"].as_str()?.to_owned(), p["metrics"].clone())))
            .collect();
        assert_eq!(
            with,
            [("queue".to_owned(), serde_json::json!({ "port": 9100 }))]
        );
    }

    #[test]
    fn the_v2_example_checks_and_declares_resources() {
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(repo("crates/plugins/apps/fixtures/v2/shop.app.json"))
                .unwrap(),
        )
        .unwrap();
        let decl = declare(&doc).unwrap_or_else(|p| panic!("{p:?}"));
        assert_eq!(decl.manifest, "shop");
        assert_eq!(
            decl.environments,
            ["development", "staging", "production", "qa"]
        );
        let prod: Vec<(&str, &str)> = decl
            .resources
            .iter()
            .filter(|r| r.environment == "production")
            .map(|r| (r.kind.as_str(), r.name.as_str()))
            .collect();
        assert_eq!(
            prod,
            [
                ("app", "shop"),
                ("app", "worker"),
                ("volume", "uploads"),
                ("job", "nightly"),
                ("database", "db")
            ]
        );
        let web = &decl.resources[0].spec;
        assert_eq!(
            web["processes"][0]["image"],
            "registry.example.com/acme/shop:dev"
        );
        assert_eq!(
            web["secrets"]["STRIPE_KEY"], "STRIPE_KEY",
            "secrets by name only"
        );
    }

    #[test]
    fn v2_cross_checks_refuse_what_does_not_hold_together() {
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(repo("crates/plugins/apps/fixtures/v2/shop.app.json"))
                .unwrap(),
        )
        .unwrap();
        for (pointer, change) in [
            ("/processes/0/image", json!("ghost")),
            ("/processes/0/volumes/0/volume", json!("ghost")),
            ("/jobs/0/image", json!("ghost")),
            ("/modes", json!(["per_tenant"])),
        ] {
            let mut bad = doc.clone();
            *bad.pointer_mut(pointer).unwrap() = change;
            let problems = check_any(&bad).unwrap_err();
            assert!(!problems.is_empty(), "{pointer}");
        }
        let mut bad = doc.clone();
        bad["volumes"][0]["name"] = json!("db");
        assert!(check_any(&bad).is_err(), "a volume named like a database");
        // Configuration is not a secret store; the message never quotes the value.
        let mut bad = doc.clone();
        bad["env"]["all"]["STRIPE_TOKEN"] = json!("plain");
        assert!(check_any(&bad).is_err(), "a secret-looking name");
        let mut bad = doc.clone();
        bad["processes"][0]["env"] = json!({ "PAYMENTS": "sk_live_abc123" });
        let problems = check_any(&bad).unwrap_err();
        assert!(
            problems
                .iter()
                .all(|p| !p.message.contains("sk_live_abc123")),
            "{problems:?}"
        );
        assert!(!problems.is_empty());
    }

    /// Version 2 keeps version 1's command-line rule too. A secret given
    /// inline to a process's `command` or `args`, or to a job's `command`, is refused (anyone who
    /// can read the resource or its release reads its arguments); the message never quotes it.
    #[test]
    fn v2_refuses_secrets_on_the_command_line() {
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(repo("crates/plugins/apps/fixtures/v2/shop.app.json"))
                .unwrap(),
        )
        .unwrap();
        // Known-good controls: the example passes, and so do a reference and a file path.
        assert!(check_any(&doc).is_ok(), "{:?}", check_any(&doc).err());
        let mut fine = doc.clone();
        fine["processes"][1]["args"] = json!(["work", "--password=$(QUEUE_PASSWORD)"]);
        fine["jobs"][0]["command"] = json!(["shop", "--token-file", "/run/secrets/token"]);
        assert!(check_any(&fine).is_ok(), "{:?}", check_any(&fine).err());
        for (part, index, field, argv) in [
            (
                "processes",
                1,
                "args",
                json!(["work", "--password=hunter2-plain"]),
            ),
            (
                "processes",
                1,
                "args",
                json!(["work", "--api-key", "abc123"]),
            ),
            ("processes", 0, "command", json!(["shop", "sk_live_abc123"])),
            (
                "jobs",
                0,
                "command",
                json!(["shop", "--db=postgres://u:hunter2-plain@db/shop"]),
            ),
        ] {
            let pointer = format!("/{part}/{index}/{field}");
            let pointer = pointer.as_str();
            let mut bad = doc.clone();
            bad[part][index][field] = argv.clone();
            let problems = check_any(&bad).expect_err(&format!("{pointer}: {argv}"));
            assert!(
                problems.iter().any(|p| p.pointer.starts_with(pointer)),
                "{pointer}: {problems:?}"
            );
            assert!(
                problems.iter().all(|p| !p.message.contains("hunter2")
                    && !p.message.contains("sk_live_abc123")
                    && !p.message.contains("abc123")),
                "{problems:?}"
            );
        }
    }

    /// A deterministic generator (no extra dependency).
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, below: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % below
        }
        fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[usize::try_from(self.next(of.len() as u64)).unwrap()]
        }
    }

    /// A random, valid v2 manifest.
    pub(crate) fn generated(seed: u64) -> Value {
        let mut rng = Lcg(seed.wrapping_add(17));
        let id = format!("app{seed}");
        let roles = ["web", "jobs", "edge"];
        let mut images = serde_json::Map::new();
        for (i, role) in roles.iter().enumerate() {
            if i == 0 || rng.next(2) == 0 {
                let repo = format!("registry{}.example.com/acme/{role}", rng.next(3));
                images.insert(
                    (*role).into(),
                    if rng.next(2) == 0 {
                        json!(repo)
                    } else {
                        json!({ "repository": repo, "pull_secret": "REGISTRY_TOKEN" })
                    },
                );
            }
        }
        let role_names: Vec<String> = images.keys().cloned().collect();
        let groups = ["", "worker", "api"];
        let volumes: Vec<Value> = (0..rng.next(3))
            .map(|i| {
                let mut v = json!({ "name": format!("vol{i}") });
                if rng.next(2) == 0 {
                    v["size_mib"] = json!(1024 * (i + 1));
                }
                v
            })
            .collect();
        let mut processes = Vec::new();
        let mut routes = Vec::new();
        for i in 0..=rng.next(3) {
            let name = format!("p{i}");
            let mut p = json!({
                "name": name,
                "image": role_names[usize::try_from(rng.next(role_names.len() as u64)).unwrap()],
                "replicas": { "dev": rng.next(3), "stage": rng.next(3), "prod": 1 + rng.next(4) },
                "resources": {
                    "requests": { "cpu": "100m", "memory": "128Mi" },
                    "limits": { "cpu": rng.pick(&["250m", "1", "2"]), "memory": rng.pick(&["256Mi", "1Gi"]) }
                }
            });
            let group = rng.pick(&groups);
            if !group.is_empty() {
                p["group"] = json!(group);
            }
            if rng.next(2) == 0 {
                p["ports"] = json!([{ "name": "http", "port": 8000 + i }]);
                if rng.next(2) == 0 {
                    routes.push(json!({
                        "name": format!("r{i}"),
                        "host": { "prod": format!("{name}.{id}.example.com"), "dev": format!("{name}-dev.{id}.example.com") },
                        "process": name, "port": "http", "path": "/",
                    }));
                }
            }
            if rng.next(3) == 0 {
                p["args"] = json!(["serve", "--fast"]);
            }
            if !volumes.is_empty() && rng.next(2) == 0 {
                p["volumes"] = json!([{ "volume": volumes[0]["name"], "path": "/data" }]);
            }
            processes.push(p);
        }
        let mut doc = json!({
            "schema_version": 2,
            "id": id,
            "name": format!("App {seed}"),
            "images": images,
            "processes": processes,
            "health": { "liveness": "/healthz", "readiness": "/readyz" },
        });
        if !routes.is_empty() {
            doc["routes"] = json!(routes);
        }
        if !volumes.is_empty() {
            doc["volumes"] = json!(volumes);
        }
        if rng.next(2) == 0 {
            doc["jobs"] = json!([{ "name": "nightly", "image": role_names[0], "command": ["run", "nightly"], "schedule": "0 3 * * *" }]);
        }
        if rng.next(2) == 0 {
            doc["databases"] = json!([{ "name": "db", "engine": rng.pick(&["postgres", "mysql", "valkey"]), "version": "17" }]);
        }
        let mut env = json!({ "all": { "MODE": "live" } });
        if rng.next(2) == 0 {
            env["prod"] = json!({ "LOG": "warn" });
        }
        if rng.next(2) == 0 {
            env["qa"] = json!({ "LOG": "debug" });
        }
        doc["env"] = env;
        if rng.next(2) == 0 {
            doc["secrets"] = json!({ "store": "openbao", "path": { "dev": "github/acme/app/env/develop/secrets", "stage": "github/acme/app/env/stage/secrets", "prod": "github/acme/app/env/main/secrets" }, "keys": ["API_TOKEN"] });
        }
        doc
    }

    /// The resources the `resources` plugin would hold after importing `doc`.
    pub(crate) fn as_stored(doc: &Value) -> Vec<ExistingResource> {
        declare(doc)
            .unwrap_or_else(|p| panic!("{p:?}\n{doc:#}"))
            .resources
            .into_iter()
            .map(|r| ExistingResource {
                environment: r.environment,
                kind: r.kind,
                name: r.name,
                spec: r.spec,
                labels: r.labels,
            })
            .collect()
    }

    /// A-H01-8 (round trip): import then export gives back the document, over generated
    /// manifests (schema version 2 on the way out).
    #[test]
    fn import_then_export_round_trips() {
        for seed in 0..300 {
            let doc = generated(seed);
            assert!(
                check_any(&doc).is_ok(),
                "seed {seed}: {:?}\n{doc:#}",
                check_any(&doc).err()
            );
            let back = export("p", None, &as_stored(&doc)).unwrap();
            assert_eq!(back, doc, "seed {seed}");
        }
        // A v1 document comes back as v2 with the same content.
        let shop: Value = serde_json::from_str(
            &std::fs::read_to_string(repo("examples/apps/acme-shop.app.json")).unwrap(),
        )
        .unwrap();
        let mut want = shop.clone();
        want["schema_version"] = json!(2);
        assert_eq!(export("p", None, &as_stored(&shop)).unwrap(), want);
    }

    /// Export reads each environment's live replica counts.
    #[test]
    fn export_reads_live_replicas() {
        let doc = generated(4);
        let mut stored = as_stored(&doc);
        let first = stored
            .iter_mut()
            .find(|r| r.environment == "staging" && r.kind == "app")
            .unwrap();
        let name = first.spec["processes"][0]["name"]
            .as_str()
            .unwrap()
            .to_owned();
        first.spec["processes"][0]["replicas"] = json!(7);
        let back = export("p", None, &stored).unwrap();
        let p = back["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name.as_str())
            .unwrap();
        assert_eq!(p["replicas"]["stage"], 7);
    }

    #[test]
    fn resources_without_a_manifest_export_as_a_skeleton() {
        let stored = vec![ExistingResource {
            environment: "production".into(),
            kind: "app".into(),
            name: "web".into(),
            spec: json!({ "image": "ghcr.io/acme/shop:1.4", "processes": [{ "name": "web", "replicas": 2 }] }),
            labels: ever_one_resources_api::labels::Labels::new(),
        }];
        let doc = export("shop", None, &stored).unwrap();
        assert_eq!(doc["id"], "shop");
        assert_eq!(doc["processes"][0]["group"], "web");
        assert_eq!(doc["images"]["web-web"], "ghcr.io/acme/shop");
        assert!(check_any(&doc).is_ok(), "{:?}", check_any(&doc).err());
    }
}
