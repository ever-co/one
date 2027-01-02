//! The manifest format `works-app` (spec 089 / H68 decisions 10 to 13, T8): an App document
//! (`.works/works.yml`, kind `app`) declares one `app` resource, in the environment the import
//! names (`production` when it names none).
//!
//! The form is the first of `runtime.alternatives[]` (else `runtime.form`, else `container`) that
//! the target runs; only `container` compiles here, to processes (`worker` and `static` wait for
//! H66's bundle). Each component is a process: the primary web component (the one
//! `domains.primaryComponent` names, else the first with the role `web`) gets the app's route,
//! and every other one is a helper beside it, with no route and so no address outside the app,
//! reached by the app's own processes alone (`reach: app`, decision 12). A component's `command` and `args` are its start command (decision 13); the
//! build's own commands stay in the document for the build. The resource's block `document`
//! keeps the path, the hash of the text and the form. The needs become resources made with the
//! app ([`crate::needs`]). What is not mapped yet (settings, jobs and the rest) is named in the
//! import's notes, never dropped silently.
//!
//! A document of a newer version than this reader knows is refused here even when a person has
//! accepted it (`app-document.accept`): the import does not know the acceptance. An accepted
//! document comes in force through its release (H10's pipeline), not through an import.

use ever_one_app_document::{AppIssueLevel, CapabilityReport, read};
use ever_one_resources_api::labels::Labels;
use ever_one_resources_api::manifests::{
    Declaration, DeclareCx, DeclaredResource, ExistingResource, MANIFEST_LABEL, ManifestFormat,
};
use ever_one_resources_api::schema::Problem;
use serde_json::{Map, Value, json};

use crate::needs;

/// Where an App document lives in its repository.
pub(crate) const PATH: &str = ".works/works.yml";
/// The environment of a document imported with none named.
const ENVIRONMENT: &str = "production";
/// The name of the port of a component and of the app's route.
const PORT: &str = "http";
/// The keys of `spec` this part maps.
const MAPPED: [&str; 8] = [
    "kind",
    "appSpecVersion",
    "runtime",
    "components",
    "build",
    "domains",
    "needs",
    "dependencies",
];

/// The `works-app` manifest format.
#[derive(Debug, Default)]
pub(crate) struct WorksApp;

impl ManifestFormat for WorksApp {
    fn id(&self) -> &'static str {
        "works-app"
    }

    /// The document as text (its YAML) or as JSON, of the kind `app`.
    fn accepts(&self, doc: &Value) -> bool {
        match doc {
            Value::String(text) => text.lines().any(|line| line.trim_end() == "kind: app"),
            Value::Object(map) => {
                map.get("kind").and_then(Value::as_str) == Some("app")
                    && map.get("spec").is_some_and(Value::is_object)
            }
            _ => false,
        }
    }

    fn names_environments(&self) -> bool {
        false
    }

    fn declare(&self, doc: &Value) -> Result<Declaration, Vec<Problem>> {
        self.declare_for(doc, &DeclareCx::default())
    }

    fn declare_for(&self, doc: &Value, cx: &DeclareCx) -> Result<Declaration, Vec<Problem>> {
        let text = match doc {
            Value::String(text) => text.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        let read = read(&text);
        let errors: Vec<Problem> = read
            .issues
            .iter()
            .filter(|issue| issue.level == AppIssueLevel::Error)
            .map(|issue| {
                Problem::new(
                    issue.path.clone(),
                    format!(
                        "{}: {} (line {}, column {})",
                        issue.code.as_str(),
                        issue.message,
                        issue.line,
                        issue.column
                    ),
                )
            })
            .collect();
        if !errors.is_empty() {
            return Err(errors);
        }
        let Some(value) = read.value.as_ref() else {
            return Err(vec![Problem::new("", "the document is empty")]);
        };
        if read.version.is_some_and(|v| v > 2) {
            return Err(vec![Problem::new(
                "/spec/appSpecVersion",
                "newer_version_not_effective: this reader knows versions 1 and 2; a person \
                 accepts a newer one with app-document.accept",
            )]);
        }
        let spec = &value["spec"];
        let form = form(spec, cx.report.as_ref())?;
        let mut notes = Vec::new();
        let mut app = processes(spec, &form, cx.report.as_ref(), &mut notes)?;
        let today = needs::today(value);
        let report = cx.report.as_ref().unwrap_or(&today);
        let environment = cx
            .environment
            .clone()
            .unwrap_or_else(|| ENVIRONMENT.to_owned());
        let name = value["name"].as_str().unwrap_or_default().to_owned();
        let made = needs::needs(
            value,
            &name,
            report,
            Some(environment.as_str()),
            helper_with_port(spec).then_some(name.as_str()),
            &mut app,
            &mut notes,
        )?;
        let mut block = document_block(&read.hash, &form, spec);
        // `targets` is a word of version 2.
        let excluded = excluded_targets(spec);
        if read.version != Some(1) && !excluded.is_empty() {
            block["targets"] = Value::Object(excluded);
        }
        app.insert("document".into(), block);
        if let Some(Value::Object(map)) = spec.get("build")
            && map.get("strategy").and_then(Value::as_str) == Some("image")
            && let Some(image) = map.get("image")
        {
            app.insert("image".into(), image.clone());
        }
        for key in spec.as_object().into_iter().flat_map(Map::keys) {
            if !MAPPED.contains(&key.as_str()) {
                notes.push(format!(
                    "/spec/{key}: kept in the App document, not mapped to the resource yet"
                ));
            }
        }
        let mut labels = Labels::new();
        labels.insert(MANIFEST_LABEL.to_owned(), name.clone());
        // The needs' resources first: the app refers to them.
        let mut resources: Vec<DeclaredResource> = made
            .into_iter()
            .map(|m| DeclaredResource {
                environment: environment.clone(),
                kind: m.kind.to_owned(),
                name: m.name,
                spec: m.spec,
                labels: labels.clone(),
            })
            .collect();
        resources.push(DeclaredResource {
            environment: environment.clone(),
            kind: "app".to_owned(),
            name: name.clone(),
            spec: Value::Object(app),
            labels,
        });
        Ok(Declaration {
            manifest: name,
            environments: vec![environment],
            resources,
            notes,
        })
    }

    /// The document lives in the repository, not in the resources: there is nothing to write back.
    fn export(
        &self,
        _project: &str,
        _manifest: Option<&str>,
        _resources: &[ExistingResource],
    ) -> Result<Value, Vec<Problem>> {
        Err(vec![Problem::new(
            "",
            format!("an App document is exported from its repository ({PATH}), not from resources"),
        )])
    }
}

/// The block `document` of the app's spec: the path, the text's hash, the form, and the needs as
/// the document states them, so a placement is checked against its target (T10).
fn document_block(hash: &str, form: &str, spec: &Value) -> Value {
    let mut block = json!({ "path": PATH, "hash": hash, "form": form });
    let needs: Vec<Value> = spec["needs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| n.is_object())
        .cloned()
        .collect();
    if !needs.is_empty() {
        block["needs"] = Value::Array(needs);
    }
    block
}

/// The kinds of target the document excludes (S1 §3.7), as it states them, for the placement
/// check. What else `targets` says of a kind was settled when the needs were made.
fn excluded_targets(spec: &Value) -> Map<String, Value> {
    spec["targets"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, said)| said["supported"] == Value::Bool(false))
        .map(|(kind, said)| {
            let mut kept = json!({ "supported": false });
            if let Some(reason) = said.get("reason") {
                kept["reason"] = reason.clone();
            }
            (kind.clone(), kept)
        })
        .collect()
}

/// The form the app runs in on this target (decision 11): `runtime.form` (else `container`), then
/// each of `runtime.alternatives[]`, the first that the target runs. A target without a report
/// is a server or a cluster of today, which runs `container`.
fn form(spec: &Value, report: Option<&CapabilityReport>) -> Result<String, Vec<Problem>> {
    let runtime = &spec["runtime"];
    let wanted: Vec<&str> = std::iter::once(runtime["form"].as_str().unwrap_or("container"))
        .chain(
            runtime["alternatives"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["form"].as_str()),
        )
        .collect();
    let today = vec!["container".to_owned()];
    let offered = report.and_then(|r| r.forms.as_ref()).unwrap_or(&today);
    match wanted
        .iter()
        .find(|form| offered.iter().any(|f| f == *form))
    {
        Some(&"container") => Ok("container".to_owned()),
        Some(form) => Err(vec![Problem::new(
            "/spec/runtime",
            format!(
                "form_unavailable: the form {form} runs as a bundle, which One does not deploy \
                 yet; the form container does"
            ),
        )]),
        None => Err(vec![Problem::new(
            "/spec/runtime",
            format!(
                "form_unavailable: the target runs {}, none of {}",
                offered.join(", "),
                wanted.join(", ")
            ),
        )]),
    }
}

/// Whether a helper of the app answers on a port: then the app has a network of its own on a
/// server, which the needs made for it join too (decision 12).
fn helper_with_port(spec: &Value) -> bool {
    let primary = primary(spec);
    spec["components"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["name"].as_str() != primary && c.get("port").is_some())
}

/// The name of the primary web component, the one the app's route goes to.
fn primary(spec: &Value) -> Option<&str> {
    spec["domains"]["primaryComponent"].as_str().or_else(|| {
        spec["components"]
            .as_array()?
            .iter()
            .find(|c| c["role"] == "web")?["name"]
            .as_str()
    })
}

/// The processes of the components, and the route of the primary web one.
fn processes(
    spec: &Value,
    form: &str,
    report: Option<&CapabilityReport>,
    notes: &mut Vec<String>,
) -> Result<Map<String, Value>, Vec<Problem>> {
    let primary = primary(spec);
    let helpers_run = report
        .and_then(|r| r.helpers.as_ref())
        .is_none_or(|h| h.iter().any(|f| f == form));
    let mut problems = Vec::new();
    let mut specs = Vec::new();
    let mut routes = Vec::new();
    let components = spec["components"].as_array().map_or(&[][..], Vec::as_slice);
    for (i, c) in components.iter().enumerate() {
        let name = c["name"].as_str().unwrap_or_default();
        let at = format!("/spec/components/{i}");
        if Some(name) == primary {
            if c.get("port").is_some() {
                routes.push(json!({ "name": name, "process": name, "port": PORT }));
            }
        } else if !helpers_run {
            problems.push(Problem::new(
                at.clone(),
                format!("form_unavailable: the target runs no helper beside the form {form}"),
            ));
        }
        let mut spec = process(c, &at, notes);
        if Some(name) != primary {
            // Decision 12: only the app's own processes reach a helper, on every target.
            spec["reach"] = Value::from("app");
        }
        specs.push(spec);
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut app = Map::new();
    app.insert("processes".into(), Value::Array(specs));
    if !routes.is_empty() {
        app.insert("routes".into(), Value::Array(routes));
    }
    Ok(app)
}

/// One component as a process of the `app` kind.
fn process(c: &Value, at: &str, notes: &mut Vec<String>) -> Value {
    let mut p = Map::new();
    p.insert("name".into(), c["name"].clone());
    for field in ["command", "args"] {
        if let Some(v) = c
            .get(field)
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        {
            p.insert(field.into(), v.clone());
        }
    }
    if let Some(port) = c.get("port") {
        p.insert("ports".into(), json!([{ "name": PORT, "port": port }]));
    }
    p.insert(
        "replicas".into(),
        c.get("replicas").cloned().unwrap_or(json!(1)),
    );
    let resources = &c["resources"];
    let cpu = resources["cpuLimit"].as_str().or(resources["cpu"].as_str());
    if let Some(cpu) = cpu {
        match cpu_millis(cpu) {
            Some(millis) => {
                p.insert("cpu_millis".into(), json!(millis));
            }
            None => notes.push(format!("{at}/resources: processor {cpu} is not read")),
        }
    }
    let memory = resources["memoryLimit"]
        .as_str()
        .or(resources["memory"].as_str());
    if let Some(memory) = memory {
        match memory_mib(memory) {
            Some(mib) => {
                p.insert("memory_mib".into(), json!(mib));
            }
            None => notes.push(format!("{at}/resources: memory {memory} is not read")),
        }
    }
    let mut probes = Map::new();
    for which in ["liveness", "readiness", "startup"] {
        let probe = &c["probes"][which];
        if let Some(path) = probe["http"].as_str() {
            probes.insert(which.into(), Value::from(path));
        } else if !probe.is_null() {
            notes.push(format!("{at}/probes/{which}: only an HTTP probe is mapped"));
        }
    }
    if !probes.is_empty() && c.get("port").is_some() {
        probes.insert("port".into(), Value::from(PORT));
        p.insert("probes".into(), Value::Object(probes));
    }
    for field in ["target", "writableRootFilesystem", "runAsUser"] {
        if c.get(field).is_some() {
            notes.push(format!("{at}/{field}: not mapped to the process yet"));
        }
    }
    Value::Object(p)
}

/// `500m`, `1`, `0.5` as thousandths of a processor.
fn cpu_millis(q: &str) -> Option<u64> {
    if let Some(m) = q.strip_suffix('m') {
        return m.parse().ok();
    }
    let cores: f64 = q
        .parse()
        .ok()
        .filter(|c: &f64| c.is_finite() && *c >= 0.0)?;
    format!("{:.0}", cores * 1000.0).parse().ok()
}

/// `512Mi`, `1Gi`, `1048576Ki` as mebibytes.
pub(crate) fn memory_mib(q: &str) -> Option<u64> {
    let (number, per_mib) = [
        ("Ki", 1.0 / 1024.0),
        ("Mi", 1.0),
        ("Gi", 1024.0),
        ("Ti", 1_048_576.0),
    ]
    .into_iter()
    .find_map(|(unit, f)| q.strip_suffix(unit).map(|n| (n, f)))?;
    let n: f64 = number
        .parse()
        .ok()
        .filter(|n: &f64| n.is_finite() && *n >= 0.0)?;
    format!("{:.0}", (n * per_mib).ceil()).parse().ok()
}

#[cfg(test)]
mod tests {
    use ever_one_app_document::CapabilityReport;
    use ever_one_resources_api::manifests::{DeclareCx, ManifestFormat};
    use serde_json::{Value, json};

    use super::{WorksApp, cpu_millis, memory_mib};

    /// The fixture of A-H68-6: a web process, a worker process, a private helper and PostgreSQL.
    const SHOP: &str = include_str!("../fixtures/a-h68-6.works.yml");

    fn report(forms: &[&str], helpers: &[&str]) -> CapabilityReport {
        serde_json::from_value(json!({ "kind": "node", "forms": forms, "helpers": helpers,
            "needs": { "sql": { "available": true, "engines": ["postgres"] } } }))
        .expect("a report")
    }

    #[test]
    fn the_web_component_gets_the_route_and_the_others_run_beside_it_with_none() {
        let doc = Value::from(SHOP);
        assert!(WorksApp.accepts(&doc));
        let cx = DeclareCx {
            report: Some(report(&["container"], &["container"])),
            environment: Some("staging".into()),
            ..DeclareCx::default()
        };
        let decl = WorksApp.declare_for(&doc, &cx).expect("declared");
        assert_eq!(decl.environments, ["staging"]);
        let [db, app] = decl.resources.as_slice() else {
            panic!("the need's database and the app: {decl:?}");
        };
        assert_eq!(
            (db.kind.as_str(), db.name.as_str()),
            ("database", "shop-db")
        );
        // The helper `search` answers on a port: the database joins the app's own network too.
        assert_eq!(
            db.spec,
            json!({ "engine": "postgres", "app_network": "shop" })
        );
        assert_eq!(app.spec["refs"], json!({ "DB_URL": "shop-db.url" }));
        assert_eq!((app.kind.as_str(), app.name.as_str()), ("app", "shop"));
        let names: Vec<&str> = app.spec["processes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["web", "worker", "search"]);
        let reach: Vec<&Value> = app.spec["processes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| &p["reach"])
            .collect();
        assert_eq!(
            reach,
            [&Value::Null, &json!("app"), &json!("app")],
            "the helpers are the app's alone"
        );
        assert_eq!(
            app.spec["routes"],
            json!([{ "name": "web", "process": "web", "port": "http" }])
        );
        let web = &app.spec["processes"][0];
        assert_eq!(web["command"], json!(["node", "server.js"]));
        assert_eq!(web["ports"], json!([{ "name": "http", "port": 3000 }]));
        assert_eq!(
            (web["cpu_millis"].as_u64(), web["memory_mib"].as_u64()),
            (Some(500), Some(512))
        );
        assert_eq!(
            web["probes"],
            json!({ "port": "http", "readiness": "/health" })
        );
        assert_eq!(app.spec["document"]["form"], "container");
        assert_eq!(app.spec["document"]["path"], ".works/works.yml");
        assert_eq!(
            app.spec["document"]["hash"].as_str().map(str::len),
            Some(64)
        );
    }

    #[test]
    fn a_target_that_runs_no_helper_or_no_container_is_named() {
        let doc = Value::from(SHOP);
        let cx = |forms: &[&str], helpers: &[&str]| DeclareCx {
            report: Some(report(forms, helpers)),
            ..DeclareCx::default()
        };
        let problems = WorksApp
            .declare_for(&doc, &cx(&["container"], &[]))
            .unwrap_err();
        let at: Vec<&str> = problems.iter().map(|p| p.pointer.as_str()).collect();
        assert_eq!(at, ["/spec/components/1", "/spec/components/2"]);
        assert!(problems[0].message.starts_with("form_unavailable: "));
        let problems = WorksApp
            .declare_for(&doc, &cx(&["worker"], &[]))
            .unwrap_err();
        assert_eq!(problems[0].pointer, "/spec/runtime");
        assert!(problems[0].message.starts_with("form_unavailable: "));
        // A worker with a container alternative runs as containers where no report says more.
        let text = "kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  runtime:\n    \
                    form: worker\n    worker:\n      entry: dist/server.js\n      \
                    compatibilityDate: 2026-10-01\n    alternatives:\n      - form: container\n";
        let decl = WorksApp.declare(&Value::from(text)).expect("declared");
        assert_eq!(decl.resources[0].spec["document"]["form"], "container");
    }

    #[test]
    fn a_document_with_errors_or_of_a_newer_version_declares_nothing() {
        let broken = Value::from("kind: app\nname: shop\nspec: [\n");
        let problems = WorksApp.declare(&broken).unwrap_err();
        assert!(
            problems[0].message.starts_with("yaml_syntax: "),
            "{problems:?}"
        );
        let newer = Value::from("kind: app\nname: shop\nspec:\n  appSpecVersion: 3\n");
        let problems = WorksApp.declare(&newer).unwrap_err();
        assert!(
            problems[0]
                .message
                .starts_with("newer_version_not_effective: "),
            "{problems:?}"
        );
        assert!(!WorksApp.accepts(&json!({ "services": { "web": {} } })));
        assert!(!WorksApp.accepts(&Value::from("services:\n  web: {}\n")));
    }

    #[test]
    fn quantities_read_as_the_kind_counts_them() {
        assert_eq!(cpu_millis("250m"), Some(250));
        assert_eq!(cpu_millis("1.5"), Some(1500));
        assert_eq!(cpu_millis("lots"), None);
        assert_eq!(memory_mib("1Gi"), Some(1024));
        assert_eq!(memory_mib("1536Ki"), Some(2));
        assert_eq!(memory_mib("512M"), None);
    }
}
