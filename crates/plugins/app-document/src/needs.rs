//! Needs on own targets (spec 089 / H68 decisions 19 to 21, T9): on a server or a cluster each
//! need of the document becomes a resource made with the app, named by the app and the need
//! (`<app>-<need>`, so two apps with a need `db` in one environment do not meet), and the app
//! receives its address as S1 §3.2 names it (`<NAME>_URL`).
//!
//! Which engine and whether the target has it at all is the shared comparison's answer
//! (`compare_with_target`), against the target's report, or against what servers and clusters
//! of today make ([`today`]), a cluster's when the document excludes servers: PostgreSQL as a database resource (H14) and SQLite as one file on a
//! volume of the app, with one copy of each process. Every other need is `need_unavailable`
//! unless it is optional (then it is left off, and the import's notes say so). The volumes of the
//! components become volume resources mounted where the component says.

use std::collections::BTreeMap;

use ever_one_app_document::{
    AppIssueLevel, CapabilityReport, ComparisonOptions, HowResolved, ResolvedNeed,
    compare_with_target,
};
use ever_one_resources_api::schema::Problem;
use serde_json::{Map, Value, json};

/// Where the volume of an SQLite need is mounted in each process.
const SQLITE_DIR: &str = "/data";
/// The size of the volume of an SQLite need, in MiB, when the document names none.
const SQLITE_MIB: u64 = 1024;

/// The longest name of a resource (the kinds' `name` pattern).
const NAME_MAX: usize = 41;

/// A resource made with the app: its kind, its name (`<app>-<local>`), the name the app knows it
/// by (the need's or the volume's) and its spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Made {
    pub(crate) kind: &'static str,
    pub(crate) name: String,
    pub(crate) local: String,
    pub(crate) spec: Value,
}

impl Made {
    fn new(kind: &'static str, app: &str, local: &str, spec: Value) -> Self {
        Self {
            kind,
            name: format!("{app}-{local}"),
            local: local.to_owned(),
            spec,
        }
    }
}

/// What the needs write into the app's spec, and the resources they make.
#[derive(Default)]
struct Out {
    made: Vec<Made>,
    /// Where in the document each of `made` comes from (its need, or its volume's first use).
    at: Vec<String>,
    refs: Map<String, Value>,
    env: Map<String, Value>,
    /// The volume (by the app's name of it) and directory of each SQLite need.
    sqlite: Vec<(String, String)>,
}

/// What servers and clusters of today offer, for an import that names no target report: the form
/// `container` with helpers beside it, and SQL as PostgreSQL or SQLite. Its kind is a server's
/// (`node`, the word the documents' `targets` use), so a document's settings for servers apply;
/// a cluster's when the document excludes servers. One that excludes both has no place here yet:
/// the comparison says so ([`needs`]).
pub(crate) fn today(value: &Value) -> CapabilityReport {
    let kind = if excludes(value, "node") && !excludes(value, "kubernetes") {
        "kubernetes"
    } else {
        "node"
    };
    serde_json::from_value(json!({
        "kind": kind,
        "forms": ["container"],
        "helpers": ["container"],
        "needs": {
            "sql": { "available": true, "engines": ["postgres", "sqlite"] },
            "outbound": { "available": true },
        },
    }))
    .unwrap_or_default()
}

/// Whether the document says it does not run on targets of `kind` (S1 §3.7).
fn excludes(value: &Value, kind: &str) -> bool {
    value["spec"]["targets"][kind]["supported"] == Value::Bool(false)
}

/// The environment variable a need's address is given in (`db` → `DB_URL`).
pub(crate) fn url_name(need: &str) -> String {
    format!("{}_URL", need.to_ascii_uppercase().replace('-', "_"))
}

/// The resources the needs and the components' volumes make, written into the app's spec
/// (`refs`, `env`, `volumes`, each process's `mounts`). With `app_network` (the app has a helper
/// that answers on a port, decision 12) each database made for it joins the app's own network on
/// a server too, so the helper reaches it.
///
/// # Errors
/// A target the document excludes, each need the target cannot give, each component that would run an SQLite need twice, and each
/// resource that would take a name another one made with the app has.
pub(crate) fn needs(
    value: &Value,
    name: &str,
    report: &CapabilityReport,
    environment: Option<&str>,
    app_network: Option<&str>,
    app: &mut Map<String, Value>,
    notes: &mut Vec<String>,
) -> Result<Vec<Made>, Vec<Problem>> {
    let options = ComparisonOptions {
        environment,
        ..ComparisonOptions::default()
    };
    let compared = compare_with_target(value, report, options);
    let mut problems: Vec<Problem> = compared
        .issues
        .iter()
        .filter(|i| i.level == AppIssueLevel::Error)
        // A target the document excludes (the comparison then says nothing of the needs, so the
        // app would be made without them), the needs' own issues, and the copies an SQLite need forbids, which the comparison
        // points at the component (or its target's setting) that asks for them.
        .filter(|i| {
            i.path.starts_with("/spec/needs")
                || i.path.starts_with("/spec/dependencies")
                || ["target_excluded", "sqlite_one_copy"].contains(&i.code.as_str())
        })
        .map(|i| Problem::new(i.path.clone(), format!("{}: {i}", i.code.as_str())))
        .collect();
    let mut out = Out::default();
    for need in &compared.needs {
        if let Err(problem) = resolve(value, name, need, &mut out, notes) {
            problems.push(problem);
        }
    }
    if let Some(network) = app_network {
        for made in out.made.iter_mut().filter(|m| m.kind == "database") {
            made.spec["app_network"] = Value::from(network);
        }
    }
    volumes(value, name, &mut out, notes);
    problems.extend(clashes(&out.made, &out.at));
    problems.extend(
        out.made
            .iter()
            .filter(|m| m.name.len() > NAME_MAX)
            .map(|m| {
                Problem::new(
                    "/name",
                    format!(
                        "out_of_range: the resource {} made for {} is longer than {NAME_MAX} \
                 characters; a shorter name of the app or of {} fits",
                        m.name, m.local, m.local
                    ),
                )
            }),
    );
    if !problems.is_empty() {
        return Err(problems);
    }
    if !out.refs.is_empty() {
        app.insert("refs".into(), Value::Object(out.refs));
    }
    if !out.env.is_empty() {
        app.insert("env".into(), Value::Object(out.env));
    }
    mount(app, &out.made, &out.sqlite, value);
    Ok(out.made)
}

/// What the target does for one need.
fn resolve(
    value: &Value,
    app: &str,
    need: &ResolvedNeed,
    out: &mut Out,
    notes: &mut Vec<String>,
) -> Result<(), Problem> {
    let at = &need.path;
    let url = url_name(&need.name);
    match need.how {
        HowResolved::Off => {
            notes.push(format!("{at}: left off; the app works without it"));
            return Ok(());
        }
        HowResolved::External => {
            notes.push(format!(
                "{at}: the person gives the address of their own, in {url}"
            ));
            return Ok(());
        }
        HowResolved::New => {}
    }
    match (need.kind.as_str(), need.engine.as_deref()) {
        ("sql", Some("sqlite")) => {
            let spec = json!({ "size_mib": SQLITE_MIB });
            out.made.push(Made::new("volume", app, &need.name, spec));
            out.at.push(at.clone());
            let dir = format!("{SQLITE_DIR}/{}", need.name);
            let file = format!("sqlite://{dir}/{}.db", need.name);
            out.env.insert(url, Value::from(file));
            out.sqlite.push((need.name.clone(), dir));
            Ok(())
        }
        ("sql", Some(engine @ ("postgres" | "mysql"))) => {
            let mut spec = json!({ "engine": engine });
            if let Some(version) = value
                .pointer(at)
                .and_then(|n| n.get("version"))
                .and_then(Value::as_str)
            {
                spec["version"] = Value::from(version);
            }
            let made = Made::new("database", app, &need.name, spec);
            out.refs
                .insert(url, Value::from(format!("{}.url", made.name)));
            out.made.push(made);
            out.at.push(at.clone());
            Ok(())
        }
        ("outbound", _) => {
            notes.push(format!("{at}: the hosts are shown, not enforced here"));
            Ok(())
        }
        (kind, _) => Err(Problem::new(
            at.clone(),
            format!("need_unavailable: One does not make a need of the type {kind} here yet"),
        )),
    }
}

fn components(value: &Value) -> &[Value] {
    value["spec"]["components"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
}

/// The components' volumes, each a volume resource named by the app and it (one per name, which
/// components may share).
fn volumes(value: &Value, app: &str, out: &mut Out, notes: &mut Vec<String>) {
    let mut sizes: BTreeMap<String, (u64, String)> = BTreeMap::new();
    for (i, c) in components(value).iter().enumerate() {
        for (j, v) in c["volumes"].as_array().into_iter().flatten().enumerate() {
            let Some(name) = v["name"].as_str() else {
                continue;
            };
            let mib = v["size"].as_str().and_then(crate::format::memory_mib);
            let (size, _) = sizes
                .entry(name.to_owned())
                .or_insert_with(|| (0, format!("/spec/components/{i}/volumes/{j}")));
            *size = (*size).max(mib.unwrap_or(SQLITE_MIB));
            if v.get("backup").is_some() {
                notes.push(format!(
                    "/spec/components/{i}/volumes/{j}/backup: the volume's backups are set on it"
                ));
            }
        }
    }
    for (name, (size_mib, at)) in sizes {
        let spec = json!({ "size_mib": size_mib });
        out.made.push(Made::new("volume", app, &name, spec));
        out.at.push(at);
    }
}

/// Each resource made with the app that would take the name of one made before it (an SQLite
/// need, a database need and a component's volume are named alike, `<app>-<name>`), at its own
/// place: two resources, or two of the app's volumes, cannot share a name.
fn clashes(made: &[Made], at: &[String]) -> Vec<Problem> {
    let mut first: BTreeMap<&str, &str> = BTreeMap::new();
    let mut out = Vec::new();
    for (m, at) in made.iter().zip(at) {
        if let Some(before) = first.get(m.name.as_str()) {
            out.push(Problem::new(
                at.clone(),
                format!(
                    "duplicate_name: {} would make the resource {}, which {before} makes too; \
                     give one of them another name",
                    m.local, m.name
                ),
            ));
        } else {
            first.insert(&m.name, at);
        }
    }
    out
}

/// The app's `volumes` and each process's `mounts`: an SQLite need's volume in every process, a
/// component's own volume where that component says.
fn mount(app: &mut Map<String, Value>, made: &[Made], sqlite: &[(String, String)], value: &Value) {
    let volumes: Vec<Value> = made
        .iter()
        .filter(|m| m.kind == "volume")
        .map(|m| json!({ "name": m.local, "resource": m.name }))
        .collect();
    if volumes.is_empty() {
        return;
    }
    app.insert("volumes".into(), Value::Array(volumes));
    let Some(processes) = app.get_mut("processes").and_then(Value::as_array_mut) else {
        return;
    };
    for (process, c) in processes.iter_mut().zip(components(value)) {
        let mut list: Vec<Value> = sqlite
            .iter()
            .map(|(volume, path)| json!({ "volume": volume, "path": path }))
            .collect();
        for v in c["volumes"].as_array().into_iter().flatten() {
            if let (Some(name), Some(path)) = (v["name"].as_str(), v["path"].as_str()) {
                list.push(json!({ "volume": name, "path": path }));
            }
        }
        if !list.is_empty() {
            process["mounts"] = Value::Array(list);
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_app_document::{CapabilityReport, read};
    use serde_json::{Map, Value, json};

    use super::{Made, needs, today};

    /// What the needs made (or the problems, each `pointer message`), the app's spec they wrote
    /// into, and the import's notes.
    type Declared = (
        Result<Vec<Made>, Vec<String>>,
        Map<String, Value>,
        Vec<String>,
    );

    /// The needs of `spec` (YAML lines under `spec:`) against `report`.
    fn declared(spec: &str, report: &CapabilityReport) -> Declared {
        declared_with(spec, report, None)
    }

    /// The same, for an app with its own network (`app_network`).
    fn declared_with(spec: &str, report: &CapabilityReport, app_network: Option<&str>) -> Declared {
        let text = format!("kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n{spec}");
        let read = read(&text);
        let value = read.value.expect("a value");
        let processes: Vec<Value> = value["spec"]["components"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| json!({ "name": c["name"] }))
            .collect();
        let mut app = Map::new();
        app.insert("processes".into(), Value::Array(processes));
        let mut notes = Vec::new();
        let made = needs(
            &value,
            "notes",
            report,
            None,
            app_network,
            &mut app,
            &mut notes,
        )
        .map_err(|problems| {
            problems
                .into_iter()
                .map(|p| format!("{} {}", p.pointer, p.message))
                .collect()
        });
        (made, app, notes)
    }

    #[test]
    fn sqlite_is_a_file_on_a_volume_of_the_app_with_one_copy() {
        let spec = "  components:\n    - name: web\n      role: web\n      port: 3000\n  \
                    needs:\n    - name: notes\n      type: sql\n      engines: [sqlite]\n      \
                    purpose: The notes.\n";
        let (made, app, _) = declared(spec, &today(&Value::Null));
        let made = made.expect("made");
        assert_eq!(made.len(), 1);
        assert_eq!(
            (made[0].kind, made[0].name.as_str()),
            ("volume", "notes-notes")
        );
        assert_eq!(
            app["env"],
            json!({ "NOTES_URL": "sqlite:///data/notes/notes.db" })
        );
        assert_eq!(
            app["volumes"],
            json!([{ "name": "notes", "resource": "notes-notes" }])
        );
        assert_eq!(
            app["processes"][0]["mounts"],
            json!([{ "volume": "notes", "path": "/data/notes" }])
        );
        let twice = spec.replace("port: 3000\n", "port: 3000\n      replicas: 2\n");
        let (made, _, _) = declared(&twice, &today(&Value::Null));
        let problems = made.expect_err("two copies of one file");
        // The shared comparison's answer, at the component that asks for the copies.
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("/spec/components/0/replicas sqlite_one_copy: ")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_need_the_target_does_not_give_is_unavailable_unless_it_is_optional() {
        let queue = "  needs:\n    - name: mails\n      type: queue\n      purpose: Mails.\n";
        let (made, _, _) = declared(queue, &today(&Value::Null));
        let problems = made.expect_err("no queue here");
        assert!(
            problems
                .iter()
                .any(|p| p.starts_with("/spec/needs/0 need_unavailable")),
            "{problems:?}"
        );
        let optional = queue.replace("type: queue\n", "type: queue\n      optional: true\n");
        let (made, _, notes) = declared(&optional, &today(&Value::Null));
        assert_eq!(made.expect("left off"), []);
        assert!(notes.iter().any(|n| n.contains("left off")), "{notes:?}");
    }

    /// A-H68-12 (in part): an app with `postgres` on a target with `sqlite` only.
    #[test]
    fn postgres_on_a_target_with_sqlite_only_is_named() {
        let spec = "  needs:\n    - name: db\n      type: sql\n      engines: [postgres]\n      \
                    purpose: Orders.\n";
        let sqlite: CapabilityReport = serde_json::from_value(json!({ "kind": "edge",
            "needs": { "sql": { "available": true, "engines": ["sqlite"] } } }))
        .unwrap();
        let (made, _, _) = declared(spec, &sqlite);
        let problems = made.expect_err("no postgres there");
        assert!(
            problems
                .iter()
                .any(|p| p.contains("sql_engine_unavailable")),
            "{problems:?}"
        );
    }

    /// S1 §3.7: a document that excludes servers is made as for a cluster, with its needs; one
    /// that excludes the target it is made for, or servers and clusters both, is refused, never
    /// made without them.
    #[test]
    fn a_document_that_excludes_servers_keeps_its_needs_and_one_that_excludes_all_is_refused() {
        let spec = |kinds: &[&str]| {
            use std::fmt::Write as _;
            let mut out = String::from(
                "  needs:\n    - name: db\n      type: sql\n      engines: [postgres]\n      \
                 purpose: Orders.\n  targets:\n",
            );
            for kind in kinds {
                let _ = write!(
                    out,
                    "    {kind}:\n      supported: false\n      reason: Not there.\n"
                );
            }
            out
        };
        let report = |kinds: &[&str]| {
            let targets: Map<String, Value> = kinds
                .iter()
                .map(|kind| ((*kind).to_owned(), json!({ "supported": false })))
                .collect();
            today(&json!({ "spec": { "targets": targets } }))
        };
        for (kinds, kind) in [
            (&["node"][..], "kubernetes"),
            (&["kubernetes"], "node"),
            (&["edge-cloud"], "node"),
        ] {
            let judged = report(kinds);
            assert_eq!(judged.kind.as_str(), kind, "{kinds:?}");
            let (made, app, _) = declared(&spec(kinds), &judged);
            let made = made.expect("made for the other kind");
            assert_eq!(made.len(), 1, "{kinds:?}: {made:?}");
            assert_eq!(app["refs"], json!({ "DB_URL": "notes-db.url" }));
        }
        for (kinds, judged) in [
            (&["node", "kubernetes"][..], report(&["node", "kubernetes"])),
            (&["node"], today(&Value::Null)),
        ] {
            let (made, _, _) = declared(&spec(kinds), &judged);
            let problems = made.expect_err("no place for it");
            assert!(
                matches!(problems.as_slice(), [one] if
                    one.starts_with("/spec/targets/node/supported target_excluded: ")),
                "{kinds:?}: {problems:?}"
            );
        }
    }

    /// Two of the app's names that would make one resource: refused at the second one, whether
    /// both are volumes (an SQLite need and a component's volume) or a database and a volume.
    #[test]
    fn two_resources_made_with_one_name_are_refused() {
        let spec = "  components:\n    - name: web\n      role: web\n      port: 3000\n      \
                    volumes:\n        - name: notes\n          path: /srv/notes\n        \
                    - name: db\n          path: /srv/db\n  \
                    needs:\n    - name: notes\n      type: sql\n      engines: [sqlite]\n      \
                    purpose: The notes.\n    - name: db\n      type: sql\n      \
                    engines: [postgres]\n      purpose: Orders.\n";
        let (made, _, _) = declared(spec, &today(&Value::Null));
        let problems = made.expect_err("two resources with one name");
        assert_eq!(problems.len(), 2, "{problems:?}");
        for (at, local) in [
            ("/spec/components/0/volumes/1", "db"),
            ("/spec/components/0/volumes/0", "notes"),
        ] {
            assert!(
                problems.iter().any(|p| p.starts_with(&format!(
                    "{at} duplicate_name: {local} would make the resource notes-{local}, which "
                ))),
                "{at}: {problems:?}"
            );
        }
        // The control: the same volumes beside needs of other names make one resource each.
        let apart = spec
            .replace("- name: notes\n      type", "- name: pages\n      type")
            .replace("- name: db\n      type", "- name: orders\n      type");
        let (made, app, _) = declared(&apart, &today(&Value::Null));
        let made = made.expect("no two names alike");
        assert_eq!(made.len(), 4, "{made:?}");
        assert_eq!(app["volumes"].as_array().map(Vec::len), Some(3), "{app:?}");
    }

    /// Decision 12: the database made for an app with a helper that answers on a port joins the
    /// app's own network on a server; without such a helper it is made as before.
    #[test]
    fn a_database_made_for_an_app_with_a_helper_joins_its_network() {
        let spec = "  components:\n    - name: web\n      role: web\n      port: 3000\n  \
                    needs:\n    - name: db\n      type: sql\n      engines: [postgres]\n      \
                    purpose: Orders.\n";
        let (made, app, _) = declared_with(spec, &today(&Value::Null), Some("notes"));
        let made = made.expect("made");
        assert_eq!(
            made[0].spec,
            json!({ "engine": "postgres", "app_network": "notes" })
        );
        assert_eq!(app["refs"], json!({ "DB_URL": "notes-db.url" }));
        let (made, _, _) = declared(spec, &today(&Value::Null));
        assert_eq!(made.expect("made")[0].spec, json!({ "engine": "postgres" }));
    }

    #[test]
    fn a_components_volume_is_a_volume_resource_mounted_where_it_says() {
        let spec = "  components:\n    - name: web\n      role: web\n      volumes:\n        \
                    - name: uploads\n          path: /srv/uploads\n          size: 2Gi\n";
        let (made, app, _) = declared(spec, &today(&Value::Null));
        let made = made.expect("made");
        assert_eq!(made[0].spec, json!({ "size_mib": 2048 }));
        assert_eq!(
            app["processes"][0]["mounts"],
            json!([{ "volume": "uploads", "path": "/srv/uploads" }])
        );
    }
}
