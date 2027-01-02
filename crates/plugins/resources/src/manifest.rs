//! `resources.import` and `resources.export` (spec 022 / H01 decision 19): config-as-code for a
//! project through the manifest formats other plugins register (`ever-app.json` from `apps`).
//!
//! **The plan is the import.** [`import`] computes, per declared resource, `create`, `update`
//! (with the changed spec and label paths) or `unchanged`, the environments to create, and the
//! resources of the manifest the document no longer declares (`missing`: never deleted unless the
//! caller asks for `prune` and confirms it). With `plan: true` it stops there and writes nothing;
//! otherwise it applies exactly that plan, through the same operations every surface uses (each
//! write with its outbox event and audit entry). Applying is idempotent by name: a second import
//! of the same document plans and changes nothing.

use ever_one_core::{Authorizer as _, OneError};
use ever_one_resources_api::labels::{self, Labels};
use ever_one_resources_api::manifests::{
    Declaration, DeclareCx, ExistingResource, MANIFEST_LABEL, changed_paths,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{self, Actor};
use crate::store::{self, Resource, ResourceFilter};

/// `resources.import`'s input.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Import {
    pub(crate) project: String,
    pub(crate) manifest: Value,
    /// Report what would change, write nothing.
    #[serde(default)]
    pub(crate) plan: bool,
    /// Also delete the manifest's resources the document no longer declares.
    #[serde(default)]
    pub(crate) prune: bool,
    /// Confirms `prune` (it deletes resources).
    #[serde(default)]
    pub(crate) confirm: bool,
    /// The environment of a format that names none (a Compose file's stack; `production`
    /// otherwise). A manifest that names its environments refuses it.
    #[serde(default)]
    pub(crate) environment: Option<String>,
}

/// One line of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Step {
    pub(crate) environment: String,
    pub(crate) kind: String,
    pub(crate) name: String,
    /// `create`, `update` or `unchanged`.
    pub(crate) action: &'static str,
    /// For an update: the changed paths (`/spec/…`, `/labels/…`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) changes: Vec<String>,
    /// The resource's id, when it exists (after an applied create too).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
}

/// A resource of the manifest the document no longer declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Missing {
    pub(crate) id: String,
    pub(crate) environment: String,
    pub(crate) kind: String,
    pub(crate) name: String,
    /// Deleted by this import (`prune` confirmed).
    pub(crate) deleted: bool,
}

/// What an import plans (and, unless `plan`, did).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Plan {
    pub(crate) format: &'static str,
    pub(crate) manifest: String,
    /// Environments the project lacks, created by the import.
    pub(crate) environments: Vec<String>,
    pub(crate) resources: Vec<Step>,
    pub(crate) missing: Vec<Missing>,
    /// Whether the plan was applied.
    pub(crate) applied: bool,
    /// The format's report: what it read but did not map (`path: why`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) notes: Vec<String>,
}

/// Every live resource of a project (all environments).
async fn live(deps: &Deps, actor: &Actor, project_id: &str) -> Result<Vec<Resource>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::resources(
        &mut conn,
        actor.workspace,
        &ResourceFilter {
            project_id: Some(project_id),
            limit: 10_000,
            ..ResourceFilter::default()
        },
    )
    .await
}

/// The labels an import writes: the person's own labels stay, the declared (system) ones are set.
fn merged_labels(current: &Labels, declared: &Labels) -> Labels {
    let mut out: Labels = current
        .iter()
        .filter(|(k, _)| !labels::is_system(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.extend(declared.iter().map(|(k, v)| (k.clone(), v.clone())));
    out
}

fn problems_text(problems: &[ever_one_resources_api::schema::Problem]) -> String {
    problems
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Plans (and unless `plan`, applies) a manifest.
#[allow(clippy::too_many_lines, reason = "plan, then apply the same plan")]
pub(crate) async fn import(deps: &Deps, actor: &Actor, input: Import) -> Result<Plan, OneError> {
    let format = deps.formats.find(&input.manifest).ok_or_else(|| {
        OneError::invalid(format!(
            "unknown-manifest: no installed format reads this document (installed: {})",
            deps.formats.ids().join(", ")
        ))
    })?;
    if input.environment.is_some() && format.names_environments() {
        return Err(OneError::invalid(format!(
            "environment-named: a `{}` manifest names its environments; leave `environment` out",
            format.id()
        )));
    }
    // Spec 089 / H68: a format may choose by the place; an import names its environment only.
    let cx = DeclareCx {
        environment: input.environment.clone(),
        ..DeclareCx::default()
    };
    let mut decl: Declaration = format
        .declare_for(&input.manifest, &cx)
        .map_err(|p| OneError::invalid(format!("invalid-manifest: {}", problems_text(&p))))?;
    if let Some(environment) = &input.environment {
        decl.environments = vec![environment.clone()];
        for resource in &mut decl.resources {
            resource.environment.clone_from(environment);
        }
    }
    if input.prune && !input.confirm && !input.plan {
        return Err(OneError::invalid(
            "confirm-required: `prune` deletes the manifest's resources the document no longer \
             declares; pass `confirm` too",
        ));
    }
    let project = ops::project(deps, actor.workspace, &input.project).await?;
    // A Zero project is Git-first: plan from the environments its `ever.yml` names now, as the
    // environments list does (an app project reads nothing here).
    if let Some(account) = actor.account {
        ops::sync_mirror(deps, &project, account).await?;
    }
    let envs = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::environments(&mut conn, actor.workspace, &project.id).await?
    };
    let to_create: Vec<String> = decl
        .environments
        .iter()
        .filter(|name| !envs.iter().any(|e| &e.name == *name))
        .cloned()
        .collect();
    let existing = live(deps, actor, &project.id).await?;
    let mut steps = Vec::new();
    for d in &decl.resources {
        // Every declared spec must be one its kind accepts, in a plan too.
        match deps.kinds.validate(&d.kind, &d.spec) {
            None => {
                return Err(OneError::invalid(format!(
                    "unknown-kind: the manifest needs the kind `{}`, which no plugin of this \
                     platform registers",
                    d.kind
                )));
            }
            Some(p) if !p.is_empty() => {
                return Err(OneError::invalid(format!(
                    "invalid-spec: {}/{} ({}): {}",
                    d.environment,
                    d.name,
                    d.kind,
                    problems_text(&p)
                )));
            }
            Some(_) => {}
        }
        // A kind managed elsewhere is its owner plugin's to make and change, never a manifest's:
        // refused before anything is written, in a plan too.
        if deps.kinds.is_managed_elsewhere(&d.kind) {
            return Err(OneError::Conflict(format!(
                "managed-elsewhere: {}/{} is of kind `{}`, which stands for something that runs \
                 outside Ever One's deploys; a manifest cannot declare it",
                d.environment, d.name, d.kind
            )));
        }
        let current = existing
            .iter()
            .find(|r| r.environment == d.environment && r.name == d.name);
        let step = match current {
            None => Step {
                environment: d.environment.clone(),
                kind: d.kind.clone(),
                name: d.name.clone(),
                action: "create",
                changes: Vec::new(),
                id: None,
            },
            Some(r) if r.kind != d.kind => {
                return Err(OneError::Conflict(format!(
                    "kind-mismatch: {}/{} is a `{}` resource, the manifest declares a `{}`",
                    d.environment, d.name, r.kind, d.kind
                )));
            }
            Some(r) => {
                let current_labels = labels::from_json(&r.labels).unwrap_or_default();
                let wanted = merged_labels(&current_labels, &d.labels);
                let mut changes: Vec<String> = changed_paths(&r.spec, &d.spec)
                    .into_iter()
                    .map(|p| format!("/spec{}", if p == "/" { String::new() } else { p }))
                    .collect();
                changes.extend(
                    changed_paths(&labels::to_json(&current_labels), &labels::to_json(&wanted))
                        .into_iter()
                        .map(|p| format!("/labels{p}")),
                );
                Step {
                    environment: d.environment.clone(),
                    kind: d.kind.clone(),
                    name: d.name.clone(),
                    action: if changes.is_empty() {
                        "unchanged"
                    } else {
                        "update"
                    },
                    changes,
                    id: Some(r.id.clone()),
                }
            }
        };
        steps.push(step);
    }
    let mut missing: Vec<Missing> = existing
        .iter()
        .filter(|r| {
            labels::from_json(&r.labels)
                .unwrap_or_default()
                .get(MANIFEST_LABEL)
                .is_some_and(|m| *m == decl.manifest)
        })
        .filter(|r| {
            !decl
                .resources
                .iter()
                .any(|d| d.environment == r.environment && d.name == r.name)
        })
        .map(|r| Missing {
            id: r.id.clone(),
            environment: r.environment.clone(),
            kind: r.kind.clone(),
            name: r.name.clone(),
            deleted: false,
        })
        .collect();
    let mut plan = Plan {
        format: format.id(),
        manifest: decl.manifest.clone(),
        environments: to_create.clone(),
        resources: steps,
        missing: missing.clone(),
        applied: false,
        notes: decl.notes.clone(),
    };
    if input.plan {
        return Ok(plan);
    }
    // The action needs `resources:write`; what the import does beyond writing needs the token
    // its own action needs, checked before anything is applied: creating environments
    // (`resources:environments`) and pruning, which deletes (`resources:delete`).
    // Both on the project (spec 044 / H23): a binding there may grant them.
    let scope = crate::scope::project(deps, actor.workspace, &input.project).await?;
    if !to_create.is_empty() {
        deps.tenancy
            .authorize_scoped(
                &actor.principal,
                actor.workspace,
                "resources:environments",
                &scope,
            )
            .await?;
    }
    if input.prune && !missing.is_empty() {
        deps.tenancy
            .authorize_scoped(
                &actor.principal,
                actor.workspace,
                "resources:delete",
                &scope,
            )
            .await?;
    }

    // Apply exactly the plan.
    for name in &to_create {
        ops::create_environment(
            deps,
            actor,
            ops::CreateEnvironment {
                project: project.slug.clone(),
                name: name.clone(),
                protected: None,
                default_placement: None,
                labels: None,
                request_key: None,
            },
        )
        .await?;
    }
    for (step, d) in plan.resources.iter_mut().zip(&decl.resources) {
        match step.action {
            "create" => {
                let created = ops::create_declared(deps, actor, &project, d).await?;
                step.id = Some(created.id);
            }
            "update" => {
                let id = step.id.clone().unwrap_or_default();
                ops::update_declared(deps, actor, &id, d).await?;
            }
            _ => {}
        }
    }
    if input.prune {
        for m in &mut missing {
            ops::delete_resource(
                deps,
                actor,
                ops::DeleteResource {
                    resource: m.id.clone(),
                    no_export: false,
                    confirm: None,
                },
            )
            .await?;
            m.deleted = true;
        }
    }
    plan.missing = missing;
    plan.applied = true;
    Ok(plan)
}

/// `resources.export`'s input.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Export {
    pub(crate) project: String,
    /// One environment's resources only.
    #[serde(default)]
    pub(crate) environment: Option<String>,
    /// Which imported manifest, when the project holds several.
    #[serde(default)]
    pub(crate) manifest: Option<String>,
    /// The format (default `ever-app`).
    #[serde(default)]
    pub(crate) format: Option<String>,
}

/// Writes the document a project's resources describe.
/// Only the resources `visible` passes are written (spec 044 / H23 decision 9).
pub(crate) async fn export(
    deps: &Deps,
    actor: &Actor,
    input: Export,
    visible: &crate::scope::Visible,
) -> Result<Value, OneError> {
    let id = input.format.as_deref().unwrap_or("ever-app");
    let format = deps
        .formats
        .get(id)
        .ok_or_else(|| OneError::invalid(format!("unknown-format: `{id}` is not installed")))?;
    let project = ops::project(deps, actor.workspace, &input.project).await?;
    let resources: Vec<ExistingResource> = live(deps, actor, &project.id)
        .await?
        .into_iter()
        .filter(|r| visible.resource(r))
        .filter(|r| {
            input
                .environment
                .as_deref()
                .is_none_or(|e| r.environment == e)
        })
        .map(|r| ExistingResource {
            labels: labels::from_json(&r.labels).unwrap_or_default(),
            environment: r.environment,
            kind: r.kind,
            name: r.name,
            spec: r.spec,
        })
        .collect();
    format
        .export(&project.slug, input.manifest.as_deref(), &resources)
        .map_err(|p| OneError::invalid(format!("unexportable: {}", problems_text(&p))))
}

/// The JSON a plan answers with.
pub(crate) fn plan_json(plan: &Plan) -> Result<Value, OneError> {
    let mut out = serde_json::to_value(plan).map_err(OneError::internal)?;
    let count = |action: &str| plan.resources.iter().filter(|s| s.action == action).count();
    out["summary"] = json!({
        "create": count("create"),
        "update": count("update"),
        "unchanged": count("unchanged"),
        "missing": plan.missing.len(),
        "environments": plan.environments.len(),
    });
    Ok(out)
}
