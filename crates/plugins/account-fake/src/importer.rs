//! The `fake` importer: a fake account's `app.project` item, or a `fake-platform.json` file, becomes
//! the Git deploy flow's input (spec 081 decision 8). Both read the same project shape, so the
//! file's plan equals the item's for the same project (scenario 4).
//!
//! The project shape: `name`, `repository` (`host:owner/name`), `branch`, `root`, `framework`,
//! `build`, `start`, `output_dir`, `runtime`, `variables` (`{ name, secret_like, default? }`),
//! `domains`, `features` (what the platform does that One has no equivalent for).
//!
//! The flow input is `deploy-flow.plan`'s own input (spec 081 plan D6): `repository`,
//! `ref`, `root`, `project`, `build` (`build`, `start`), `variables` (each name `given`: its
//! value comes with the apply, given, copied, or the platform's default), `domain: generated`.
//! What the flow detects again (framework, output directory, runtime) is a finding; a command or
//! an address that holds what looks like a credential never enters a plan.

use std::collections::BTreeMap;

use ever_one_account_api::kinds;
use ever_one_importer_api::{
    ImportError, ImportFinding, ImportPlan, ImportSource, ImportVariable, Importer, Level, Reads,
    Unmapped,
};
use serde_json::{Map, Value, json};

/// The importer's id.
pub const ID: &str = "fake";

/// The project file it reads.
pub const FILE: &str = "fake-platform.json";

/// The longest project name the deploy flow takes.
const MAX_PROJECT: usize = 100;

/// The `fake` importer.
#[derive(Debug, Clone, Copy, Default)]
pub struct FakeImporter;

fn text<'a>(project: &'a Value, field: &str) -> Option<&'a str> {
    project
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Whether `text`, as the project fact `field`, is kept whole by the facts' cleaning: nothing in
/// it looks like a credential (a `NAME=value` with a secret's name, a URL's user part, a value
/// that looks like a key).
fn clean(field: &str, text: &str) -> bool {
    let kept = kinds::keep_facts(
        kinds::PROJECT,
        BTreeMap::from([(field.to_owned(), Value::String(text.to_owned()))]),
    );
    kept.get(field).and_then(Value::as_str) == Some(text)
}

fn finding(code: &str, level: Level, subject: &str, fix: String) -> ImportFinding {
    ImportFinding {
        code: code.into(),
        level,
        subject: subject.into(),
        fix,
    }
}

/// The plan of one project.
#[allow(
    clippy::too_many_lines,
    reason = "one mapping per field of the project, read top to bottom"
)]
fn plan_of(project: &Value) -> Result<ImportPlan, ImportError> {
    let repository = text(project, "repository")
        .ok_or_else(|| ImportError::Invalid("the project has no repository".into()))?;
    if !clean("repository", repository) {
        return Err(ImportError::Invalid(
            "the project's repository address holds a credential: connect the repository's host instead"
                .into(),
        ));
    }
    let name: String = text(project, "name")
        .unwrap_or("imported")
        .chars()
        .take(MAX_PROJECT)
        .collect();
    let mut findings = Vec::new();
    if let Some(framework) = text(project, "framework") {
        findings.push(finding(
            "framework.detected_again",
            Level::Info,
            framework,
            "One detects the framework again from the repository; the deploy plan shows both."
                .into(),
        ));
    }
    let mut build = Map::new();
    for (field, key) in [("build", "build"), ("start", "start")] {
        let Some(command) = text(project, field) else {
            continue;
        };
        if clean(field, command) {
            build.insert(key.to_owned(), Value::String(command.to_owned()));
        } else {
            findings.push(finding(
                "build.command_left_out",
                Level::Warning,
                field,
                format!(
                    "The platform's {field} command holds what looks like a credential, so One leaves it out: One detects the command again, or set it in the build settings after the import."
                ),
            ));
        }
    }
    for (field, what) in [("output_dir", "output directory"), ("runtime", "runtime")] {
        let Some(value) = text(project, field) else {
            continue;
        };
        let fix = if clean(field, value) {
            format!(
                "One detects the {what} again from the repository; the platform's was `{value}`."
            )
        } else {
            format!("One detects the {what} again from the repository.")
        };
        findings.push(finding("build.detected_again", Level::Info, field, fix));
    }
    let mut chosen = Map::new();
    let mut variables = Vec::new();
    for variable in project
        .get("variables")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = text(variable, "name") else {
            continue;
        };
        // A default that may be a secret is never copied into a plan: the variable needs a value.
        let secret_like = variable
            .get("secret_like")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| kinds::looks_secret(name));
        let default = variable
            .get("default")
            .and_then(Value::as_str)
            .filter(|_| !secret_like)
            .map(str::to_owned);
        if default.is_none() {
            findings.push(finding(
                "variable.value_needed",
                Level::Warning,
                name,
                "Give it a value when you import, or tick \"Copy values\".".into(),
            ));
        }
        chosen.insert(name.to_owned(), Value::String("given".into()));
        variables.push(ImportVariable {
            name: name.to_owned(),
            secret_like,
            default,
        });
    }
    for domain in project
        .get("domains")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        findings.push(finding(
            "domain.move",
            Level::Info,
            domain,
            "Point the domain's records at One when you are ready; One never moves a domain by itself."
                .into(),
        ));
    }
    let unmapped = project
        .get("features")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|feature| Unmapped {
            feature: feature.to_owned(),
            detail: "No equivalent in One; see docs/platform/connected-accounts.md.".into(),
        })
        .collect();
    let mut flow = Map::new();
    flow.insert("repository".into(), json!(repository));
    flow.insert(
        "ref".into(),
        json!(text(project, "branch").unwrap_or("main")),
    );
    if let Some(root) = text(project, "root")
        .map(|r| r.trim().trim_matches('/'))
        .filter(|r| !r.is_empty())
    {
        flow.insert("root".into(), json!(root));
    }
    flow.insert("project".into(), json!(name));
    if !build.is_empty() {
        flow.insert("build".into(), Value::Object(build));
    }
    if !chosen.is_empty() {
        flow.insert("variables".into(), Value::Object(chosen));
    }
    flow.insert("domain".into(), json!("generated"));
    Ok(ImportPlan {
        flow_input: Value::Object(flow),
        findings,
        unmapped,
        variables,
    })
}

impl Importer for FakeImporter {
    fn id(&self) -> &'static str {
        ID
    }

    fn reads(&self) -> Reads {
        Reads {
            item_kinds: vec![(crate::PROVIDER, kinds::PROJECT)],
            files: vec![FILE],
        }
    }

    fn plan(&self, source: &ImportSource) -> Result<ImportPlan, ImportError> {
        match source {
            ImportSource::AccountItem {
                provider,
                kind,
                described,
            } => {
                if provider != crate::PROVIDER || kind != kinds::PROJECT {
                    return Err(ImportError::Unsupported(format!("{provider}/{kind}")));
                }
                let mut project = if described.details.is_object() {
                    described.details.clone()
                } else {
                    serde_json::to_value(&described.object.facts)
                        .map_err(|e| ImportError::Invalid(e.to_string()))?
                };
                if project.get("name").is_none() {
                    project["name"] = Value::String(described.object.name.clone());
                }
                plan_of(&project)
            }
            ImportSource::ProjectFile { name, content } => {
                if content.len() > ever_one_importer_api::MAX_FILE_BYTES {
                    return Err(ImportError::Invalid(format!("{name} is larger than 1 MiB")));
                }
                let file: Value = serde_json::from_slice(content)
                    .map_err(|e| ImportError::Unreadable(format!("{name}: {e}")))?;
                plan_of(file.get("project").unwrap_or(&file))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ever_one_account_api::{Described, ProviderObject};
    use ever_one_importer_api::{ImportError, ImportSource, ImportVariable, Importer, Level};
    use serde_json::json;

    use super::FakeImporter;
    use crate::fixtures;

    fn item() -> ImportSource {
        let small = fixtures::named("small").unwrap();
        let object = small.object("app.project", "prj-1").unwrap().clone();
        ImportSource::AccountItem {
            provider: "fake".into(),
            kind: "app.project".into(),
            described: Box::new(Described {
                object,
                details: small.details["app.project:prj-1"].clone(),
                values: None,
            }),
        }
    }

    fn file(project: &serde_json::Value) -> ImportSource {
        ImportSource::ProjectFile {
            name: "fake-platform.json".into(),
            content: serde_json::to_vec(&json!({ "project": project })).unwrap(),
        }
    }

    /// A-H60-5 (golden): the `fake` importer's plan of `small`'s project equals the stored
    /// plan; a change of either fails until the stored plan is updated on purpose.
    #[test]
    fn the_fake_plan_equals_the_stored_plan() {
        let stored = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join("imports")
            .join("fake-project.plan.json");
        ever_one_importer_api::testing::golden(&FakeImporter, &item(), &stored).unwrap();
    }

    /// The flow input is `deploy-flow.plan`'s own input: names and where each value comes from,
    /// never a value; the defaults travel beside it, in `variables`.
    #[test]
    fn a_project_becomes_the_deploy_flow_input_with_findings() {
        let plan = FakeImporter.plan(&item()).unwrap();
        assert_eq!(
            plan.flow_input,
            json!({
                "repository": "github.com:acme/shop",
                "ref": "main",
                "project": "shop",
                "build": { "build": "npm run build", "start": "npm start" },
                "variables": { "DATABASE_URL": "given", "NEXT_PUBLIC_SITE": "given" },
                "domain": "generated"
            })
        );
        assert_eq!(
            plan.variables,
            vec![
                ImportVariable {
                    name: "DATABASE_URL".into(),
                    secret_like: true,
                    default: None
                },
                ImportVariable {
                    name: "NEXT_PUBLIC_SITE".into(),
                    secret_like: false,
                    default: Some("https://shop.example.test".into())
                },
            ]
        );
        let codes: Vec<(&str, &str, Level)> = plan
            .findings
            .iter()
            .map(|f| (f.code.as_str(), f.subject.as_str(), f.level))
            .collect();
        assert_eq!(
            codes,
            vec![
                ("framework.detected_again", "nextjs", Level::Info),
                ("build.detected_again", "output_dir", Level::Info),
                ("build.detected_again", "runtime", Level::Info),
                ("variable.value_needed", "DATABASE_URL", Level::Warning),
                ("domain.move", "shop.example.test", Level::Info),
            ]
        );
        assert_eq!(plan.unmapped[0].feature, "scheduled_functions");
        // Names only: no value of the fixture is in the plan.
        assert!(
            !serde_json::to_string(&plan)
                .unwrap()
                .contains("small-fixture-value")
        );
    }

    #[test]
    fn a_secret_looking_default_is_never_copied_into_a_plan() {
        let leaky = fixtures::named("leaky").unwrap();
        let source = ImportSource::AccountItem {
            provider: "fake".into(),
            kind: "app.project".into(),
            described: Box::new(Described {
                object: leaky.object("app.project", "prj-l").unwrap().clone(),
                details: leaky.details["app.project:prj-l"].clone(),
                values: None,
            }),
        };
        let plan = FakeImporter.plan(&source).unwrap();
        let text = serde_json::to_string(&plan).unwrap();
        assert!(!text.contains(fixtures::LEAK), "{text}");
        assert_eq!(
            plan.flow_input["variables"],
            json!({ "API_TOKEN": "given", "PORT": "given" })
        );
        assert_eq!(
            plan.variables,
            vec![
                ImportVariable {
                    name: "API_TOKEN".into(),
                    secret_like: true,
                    default: None
                },
                ImportVariable {
                    name: "PORT".into(),
                    secret_like: false,
                    default: Some("3000".into())
                },
            ],
            "control: a plain default is kept"
        );
    }

    /// A command that holds what looks like a credential is left out, with a warning (control: a
    /// plain one is kept); a repository address that holds one is refused.
    #[test]
    fn a_command_or_an_address_holding_a_credential_is_never_planned() {
        let plan = FakeImporter
            .plan(&file(&json!({
                "repository": "github.com:acme/leaky",
                "start": "API_TOKEN=SENTINEL-H60-LEAK-START npm start",
                "build": "npm run build"
            })))
            .unwrap();
        let text = serde_json::to_string(&plan).unwrap();
        assert!(!text.contains(fixtures::LEAK), "{text}");
        assert_eq!(
            plan.flow_input["build"],
            json!({ "build": "npm run build" })
        );
        assert!(
            plan.findings
                .iter()
                .any(|f| f.code == "build.command_left_out"
                    && f.subject == "start"
                    && f.level == Level::Warning),
            "{:?}",
            plan.findings
        );
        let refused = FakeImporter.plan(&file(&json!({
            "repository": "https://ci:SENTINEL-H60-LEAK-URL@git.example.test/acme/leaky"
        })));
        match refused {
            Err(ImportError::Invalid(why)) => assert!(!why.contains(fixtures::LEAK), "{why}"),
            other => panic!("{other:?}"),
        }
        // A root other than the repository's own is kept, without its slashes.
        let rooted = FakeImporter
            .plan(&file(
                &json!({ "repository": "github.com:acme/mono", "root": "/apps/web/" }),
            ))
            .unwrap();
        assert_eq!(rooted.flow_input["root"], "apps/web");
        assert!(
            FakeImporter
                .plan(&item())
                .unwrap()
                .flow_input
                .get("root")
                .is_none()
        );
    }

    #[test]
    fn the_file_gives_the_same_plan_as_the_item() {
        let small = fixtures::named("small").unwrap();
        assert_eq!(
            FakeImporter
                .plan(&file(&small.details["app.project:prj-1"]))
                .unwrap(),
            FakeImporter.plan(&item()).unwrap()
        );
        let broken = ImportSource::ProjectFile {
            name: "fake-platform.json".into(),
            content: b"{ not json".to_vec(),
        };
        assert!(matches!(
            FakeImporter.plan(&broken),
            Err(ImportError::Unreadable(_))
        ));
        let other = ImportSource::AccountItem {
            provider: "fake".into(),
            kind: "cloud.server".into(),
            described: Box::new(Described {
                object: ProviderObject::new("cloud.server", "1", "x"),
                details: json!({}),
                values: None,
            }),
        };
        assert!(matches!(
            FakeImporter.plan(&other),
            Err(ImportError::Unsupported(_))
        ));
    }
}
