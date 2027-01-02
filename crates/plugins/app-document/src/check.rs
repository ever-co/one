//! The check against a target (spec 089 / H68 decision 9, T10): an `app` resource that an App
//! document declared (its spec has the block `document`) is placed only on a target that can run
//! it. The target's report is made from its `Capabilities` ([`report_of`]), and the shared
//! comparison judges the form, the helpers beside it and the needs. A refusal names the targets
//! of the workspace that would fit.
//!
//! [`SpecRule`] refuses a spec whose block `document` names a form that does not compile here
//! (only `container` does, decision 11): the block is the format's, never written by hand. It also
//! refuses more than one copy of a process that writes an SQLite need's file, which the import
//! refuses too: the number of copies is a field of the app that a person can change later.

use async_trait::async_trait;
use ever_one_app_document::{
    AppIssueLevel, CapabilityReport, ComparisonOptions, compare_with_target,
};
use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::{TargetDirectory, TargetKind, TargetRow, VolumeSupport};
use ever_one_resources_api::schema::Problem;
use ever_one_resources_api::slots::{
    PlacementCheck, PlacementCheckRequest, SpecCheck, SpecCheckRequest,
};
use serde_json::{Value, json};

/// What a target of One can give an App document, from what it says it can do: containers with
/// helpers beside them, outbound hosts shown, and SQL where it keeps volumes, as PostgreSQL (a
/// database resource, whose data is a volume of its own: spec 035 / H14) or SQLite (a file on a
/// volume of the app). Every server keeps volumes (its adapter says so for every row); a cluster
/// without storage does not.
pub(crate) fn report_of(target: &TargetRow) -> CapabilityReport {
    let caps = &target.capabilities;
    let sql = if caps.volumes == VolumeSupport::None {
        json!({ "available": false })
    } else {
        json!({ "available": true, "engines": ["postgres", "sqlite"] })
    };
    let mut report = json!({
        "target": target.name,
        "kind": document_kind(target.kind),
        "forms": ["container"],
        "helpers": ["container"],
        "needs": {
            "sql": sql,
            "outbound": { "available": true },
        },
    });
    if !caps.regions.is_empty() {
        report["regions"] = json!(caps.regions);
    }
    serde_json::from_value(report).unwrap_or_default()
}

/// The word of the documents' `targets` for a kind of target (S1 §3.7): a pool of servers is a
/// server to them, and a cluster is one however it is written to.
fn document_kind(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::NodePool => TargetKind::Node.as_str(),
        TargetKind::Gitops => TargetKind::Kubernetes.as_str(),
        other => other.as_str(),
    }
}

/// The App document an `app` spec stands for, as far as a placement needs it: the form, one
/// component per process (the one the route goes to is the web one), the needs and the kinds of
/// target the document excludes.
pub(crate) fn document_of(spec: &Value) -> Option<Value> {
    let block = spec.get("document")?;
    let routed: Vec<&str> = spec["routes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["process"].as_str())
        .collect();
    let components: Vec<Value> = spec["processes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["name"].as_str())
        .map(|name| {
            let role = if routed.contains(&name) {
                "web"
            } else {
                "worker"
            };
            json!({ "name": name, "role": role })
        })
        .collect();
    let mut inner = json!({
        "appSpecVersion": 2,
        "runtime": { "form": block["form"].as_str().unwrap_or("container") },
        "components": components,
    });
    for key in ["needs", "targets"] {
        if let Some(said) = block.get(key) {
            inner[key] = said.clone();
        }
    }
    Some(json!({ "kind": "app", "spec": inner }))
}

/// The errors of the comparison, as problems.
fn refusals(
    document: &Value,
    report: &CapabilityReport,
    others: &[CapabilityReport],
) -> Vec<Problem> {
    let options = ComparisonOptions {
        others,
        ..ComparisonOptions::default()
    };
    let compared = compare_with_target(document, report, options);
    let fits = if compared.fits.is_empty() {
        String::new()
    } else {
        format!(" Targets that fit: {}.", compared.fits.join(", "))
    };
    compared
        .issues
        .iter()
        .filter(|i| i.level == AppIssueLevel::Error)
        .map(|i| Problem::new(i.path.clone(), format!("{}: {i}{fits}", i.code.as_str())))
        .collect()
}

/// The placement check.
pub(crate) struct Placed {
    pub(crate) targets: TargetDirectory,
}

#[async_trait]
impl PlacementCheck for Placed {
    async fn check(&self, request: PlacementCheckRequest<'_>) -> Result<Vec<Problem>, OneError> {
        if request.kind != "app" {
            return Ok(Vec::new());
        }
        let Some(document) = document_of(request.spec) else {
            return Ok(Vec::new());
        };
        let Some(target) = self.targets.resolve(&request.placement.target).await? else {
            return Ok(Vec::new());
        };
        let report = report_of(&target);
        if refusals(&document, &report, &[]).is_empty() {
            return Ok(Vec::new());
        }
        // Refused: name the workspace's targets that would fit.
        let others: Vec<CapabilityReport> = self
            .targets
            .list(request.workspace, None)
            .await?
            .iter()
            .filter(|listed| listed.row.id != target.id)
            .map(|listed| report_of(&listed.row))
            .collect();
        Ok(refusals(&document, &report, &others))
    }
}

/// The spec check: the block `document` names a form that compiles here, and one copy writes an
/// SQLite file.
pub(crate) struct SpecRule;

#[async_trait]
impl SpecCheck for SpecRule {
    async fn check(&self, request: SpecCheckRequest<'_>) -> Result<Vec<Problem>, OneError> {
        if request.kind != "app" {
            return Ok(Vec::new());
        }
        let mut problems: Vec<Problem> = form_problem(request.spec).into_iter().collect();
        problems.extend(copies_problems(request.spec));
        Ok(problems)
    }
}

fn form_problem(spec: &Value) -> Option<Problem> {
    let form = spec.get("document")?.get("form")?.as_str()?;
    (form != "container").then(|| {
        Problem::new(
            "/document/form",
            format!(
                "form_unavailable: the form {form} runs as a bundle, which One does not deploy yet"
            ),
        )
    })
}

/// Each process that would run an SQLite need more than once. Which needs are SQLite is what the
/// import made, a file named in the app's `env` (`sqlite://…`): a need may allow other engines too.
fn copies_problems(spec: &Value) -> Vec<Problem> {
    let needs = spec["document"]["needs"].as_array();
    let Some(need) = needs
        .into_iter()
        .flatten()
        .filter_map(|n| n["name"].as_str())
        .find(|name| {
            spec["env"][crate::needs::url_name(name)]
                .as_str()
                .is_some_and(|url| url.starts_with("sqlite:"))
        })
    else {
        return Vec::new();
    };
    spec["processes"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, p)| p["replicas"].as_u64().is_some_and(|n| n > 1))
        .map(|(i, _)| {
            Problem::new(
                format!("/processes/{i}/replicas"),
                format!(
                    "sqlite_one_copy: the need {need} is one SQLite file, which one copy of each \
                     process writes"
                ),
            )
        })
        .collect()
}

#[cfg(test)]
mod bytes;

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload_target::{TargetKind, TargetRow, VolumeSupport};
    use serde_json::json;

    use ever_one_resources_api::manifests::ManifestFormat as _;

    use super::{copies_problems, document_of, form_problem, refusals, report_of};

    fn target(name: &str, volumes: VolumeSupport) -> TargetRow {
        let mut row = TargetRow::new(format!("tgt_{name}"), TargetKind::Node, name);
        row.capabilities.volumes = volumes;
        row
    }

    fn app(needs: &serde_json::Value) -> serde_json::Value {
        json!({
            "processes": [{ "name": "web" }, { "name": "search" }],
            "routes": [{ "name": "web", "process": "web", "port": "http" }],
            "document": { "path": ".works/works.yml", "hash": "0".repeat(64),
                "form": "container", "needs": needs },
        })
    }

    #[test]
    fn a_target_without_volumes_has_no_sqlite_and_the_refusal_names_one_that_fits() {
        let doc = document_of(&app(&json!([{ "name": "notes", "type": "sql",
            "engines": ["sqlite"], "purpose": "Notes." }])))
        .unwrap();
        assert_eq!(
            doc["spec"]["components"][1],
            json!({ "name": "search", "role": "worker" })
        );
        let bare = report_of(&target("bare", VolumeSupport::None));
        let disk = report_of(&target("disk", VolumeSupport::Local));
        assert!(refusals(&doc, &disk, &[]).is_empty());
        let refused = refusals(&doc, &bare, std::slice::from_ref(&disk));
        assert!(!refused.is_empty());
        assert!(
            refused[0].message.contains("Targets that fit: disk."),
            "{refused:?}"
        );
    }

    /// A database keeps its data on a volume of its own (H14), so PostgreSQL needs a target that
    /// keeps volumes too.
    #[test]
    fn postgres_needs_volumes_too_and_a_spec_without_the_block_is_not_judged() {
        let doc = document_of(&app(&json!([{ "name": "db", "type": "sql",
            "engines": ["postgres"], "purpose": "Orders." }])))
        .unwrap();
        let disk = report_of(&target("disk", VolumeSupport::Local));
        assert!(refusals(&doc, &disk, &[]).is_empty());
        let refused = refusals(
            &doc,
            &report_of(&target("bare", VolumeSupport::None)),
            std::slice::from_ref(&disk),
        );
        assert!(
            refused
                .first()
                .is_some_and(|p| p.message.contains("Targets that fit: disk.")),
            "{refused:?}"
        );
        assert_eq!(document_of(&json!({ "processes": [] })), None);
        assert_eq!(form_problem(&app(&json!([]))), None);
        let mut worker = app(&json!([]));
        worker["document"]["form"] = json!("worker");
        assert_eq!(
            form_problem(&worker).map(|p| p.pointer),
            Some("/document/form".into())
        );
    }

    /// From the import to the placement: a kind of target the document excludes is refused there,
    /// under each of One's names for it, and the app is made with its needs for the other kind.
    #[test]
    fn an_excluded_target_is_refused_where_the_imported_app_is_placed() {
        let text = |kind: &str| {
            serde_json::Value::from(format!(
                "kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  build:\n    strategy: dockerfile\n  components:\n    \
                 - name: web\n      role: web\n      port: 3000\n  needs:\n    - name: db\n      \
                 type: sql\n      engines: [postgres]\n      purpose: Orders.\n  targets:\n    \
                 {kind}:\n      supported: false\n      reason: It was not tried there.\n"
            ))
        };
        let on = |kind: TargetKind| {
            let mut row = TargetRow::new(format!("tgt_{}", kind.as_str()), kind, kind.as_str());
            row.capabilities.volumes = VolumeSupport::Network;
            report_of(&row)
        };
        let servers = [TargetKind::Node, TargetKind::NodePool];
        let clusters = [TargetKind::Kubernetes, TargetKind::Gitops];
        for (excluded, refused, fit) in [
            ("node", servers, clusters),
            ("kubernetes", clusters, servers),
        ] {
            let decl = crate::format::WorksApp
                .declare(&text(excluded))
                .expect("declared");
            let [db, app] = decl.resources.as_slice() else {
                panic!("the need's database and the app: {decl:?}");
            };
            assert_eq!(db.kind, "database");
            assert_eq!(app.spec["refs"], json!({ "DB_URL": "notes-db.url" }));
            assert_eq!(
                app.spec["document"]["targets"],
                json!({ excluded: { "supported": false, "reason": "It was not tried there." } })
            );
            let doc = document_of(&app.spec).expect("the block");
            for kind in fit {
                let problems = refusals(&doc, &on(kind), &[]);
                assert!(problems.is_empty(), "{kind:?}: {problems:?}");
            }
            let named = format!(" Targets that fit: {}.", fit[0].as_str());
            for kind in refused {
                let problems = refusals(&doc, &on(kind), &[on(fit[0])]);
                assert!(
                    matches!(problems.as_slice(), [one]
                        if one.pointer == format!("/spec/targets/{excluded}/supported")
                            && one.message.starts_with("target_excluded: ")
                            && one.message.ends_with(&named)),
                    "{kind:?}: {problems:?}"
                );
            }
        }
    }

    /// The import refuses two copies of a process that writes an SQLite file; so does a later
    /// change of the app. A need that allows SQLite and was made as PostgreSQL has no such limit.
    #[test]
    fn a_second_copy_beside_an_sqlite_file_is_refused_after_the_import_too() {
        let mut spec = app(&json!([{ "name": "notes", "type": "sql",
            "engines": ["sqlite", "postgres"], "purpose": "Notes." }]));
        spec["env"] = json!({ "NOTES_URL": "sqlite:///data/notes/notes.db" });
        assert!(copies_problems(&spec).is_empty());
        spec["processes"][0]["replicas"] = json!(1);
        assert!(copies_problems(&spec).is_empty());
        spec["processes"][1]["replicas"] = json!(2);
        let problems = copies_problems(&spec);
        assert!(
            matches!(problems.as_slice(), [one] if one.pointer == "/processes/1/replicas"
                && one.message.starts_with("sqlite_one_copy: ")),
            "{problems:?}"
        );
        spec["env"] = json!({});
        spec["refs"] = json!({ "NOTES_URL": "notes-notes.url" });
        assert!(copies_problems(&spec).is_empty());
    }
}
