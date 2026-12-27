//! Resource-model actions — the assistant's tools, `/v1/actions` (`ever-one call`, `ever-one env`,
//! `ever-one resources`), MCP, and the routes under `/v1/resources` (spec 022 / H01 decision 20).
//!
//! Names are in the plugin's namespace (`resources.…`, the host's rule for action ids): the
//! spec's `environments.create` is `resources.environments.create`.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{AccessScope, OneError};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext, Scoping};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{self, Actor};

pub(crate) fn actor(cx: &ActionContext) -> Actor {
    Actor {
        principal: cx.principal.clone(),
        account: cx.principal.account(),
        workspace: cx.workspace,
    }
}

fn parse<T: DeserializeOwned>(input: Value) -> Result<T, OneError> {
    serde_json::from_value(input).map_err(|e| OneError::invalid(format!("invalid-input: {e}")))
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, OneError> {
    serde_json::to_value(value).map_err(OneError::internal)
}

fn not_started() -> OneError {
    OneError::NotConfigured("the resources plugin is not started".into())
}

/// One action. After the schema, `filtered` marks a list (the permission anywhere; the body
/// returns only what the principal reaches) and `object(|deps, cx, input| scope)` an action on
/// the object the scope expression looks up (spec 044 / H23 decision 9). Without either, the
/// permission is checked in the workspace.
macro_rules! action {
    (@impl $ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, { $($extra:tt)* }, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        pub(crate) struct $ty(pub(crate) Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            fn destructive(&self) -> bool {
                $destructive
            }
            $($extra)*
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(not_started)?;
                $body
            }
        }
    };
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, filtered, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        action!(@impl $ty, $name, $desc, $perm, $destructive, $schema, {
            fn scoping(&self) -> Scoping {
                Scoping::Filtered
            }
        }, |$deps, $cx, $input| $body);
    };
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, object(|$sd:ident, $scx:ident, $sin:ident| $scope:expr), |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        action!(@impl $ty, $name, $desc, $perm, $destructive, $schema, {
            fn scoping(&self) -> Scoping {
                Scoping::Object
            }
            async fn object_scope(&self, $scx: &ActionContext, $sin: &Value) -> Result<AccessScope, OneError> {
                let $sd = self.0.as_ref().ok_or_else(not_started)?;
                $scope
            }
        }, |$deps, $cx, $input| $body);
    };
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        action!(@impl $ty, $name, $desc, $perm, $destructive, $schema, {}, |$deps, $cx, $input| $body);
    };
}

/// The object an input field names, as a scope.
macro_rules! scope_of {
    ($lookup:ident, $deps:ident, $cx:ident, $input:ident, $field:literal) => {
        crate::scope::$lookup($deps, $cx.workspace, required_str($input, $field)?).await
    };
}

fn labels_schema() -> Value {
    json!({ "type": "object", "description": "key=value labels (at most 32; `ever.*` keys are set by the platform)",
            "additionalProperties": { "type": "string", "maxLength": 63 } })
}

fn placement_schema() -> Value {
    json!({ "type": ["object", "null"], "description": "{ target, pool?, constraints? } (spec H03 validates targets)",
            "properties": {
                "target": { "type": "string", "minLength": 1, "maxLength": 120 },
                "pool": { "type": "string" },
                "constraints": { "type": "object" }
            },
            "required": ["target"], "additionalProperties": false })
}

// ── environments ────────────────────────────────────────────────────────────

action!(
    ListEnvironments,
    "resources.environments.list",
    "List a project's environments: the built-ins (production, preview, development) and custom ones.",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" }
    }, "required": ["project"], "additionalProperties": false }),
    filtered,
    |deps, cx, input| {
        let slug = required_str(&input, "project")?;
        let visible =
            crate::scope::Visible::of(deps, &cx.principal, cx.workspace, "resources:read", slug)
                .await?;
        let mut envs = ops::list_environments(deps, &actor(cx), slug).await?;
        envs.retain(|e| visible.environment(e));
        to_json(&envs)
    }
);

action!(
    GetEnvironment,
    "resources.environments.get",
    "Show one environment by id (env_…).",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "environment": { "type": "string", "description": "The environment's id (env_…)" }
    }, "required": ["environment"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(environment, deps, cx, input, "environment")),
    |deps, cx, input| {
        to_json(
            &ops::get_environment(deps, &actor(cx), required_str(&input, "environment")?).await?,
        )
    }
);

action!(
    CreateEnvironment,
    "resources.environments.create",
    "Create a custom environment (e.g. staging) in a project; on a Zero project it is written to ever.yml first.",
    "resources:environments",
    false,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "name": { "type": "string", "minLength": 1, "maxLength": 31, "description": "[a-z][a-z0-9-]{0,30}, not a built-in name" },
        "protected": { "type": "boolean" },
        "default_placement": placement_schema(),
        "labels": labels_schema(),
        "request_key": crate::request_keys::schema()
    }, "required": ["project", "name"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(project, deps, cx, input, "project")),
    |deps, cx, input| {
        let (env, git) = ops::create_environment(deps, &actor(cx), parse(input)?).await?;
        let mut out = to_json(&env)?;
        if let (Value::Object(map), Some(git)) = (&mut out, git) {
            map.insert("git".into(), to_json(&git)?);
        }
        Ok(out)
    }
);

action!(
    UpdateEnvironment,
    "resources.environments.update",
    "Change an environment's protection, default placement, labels or deploy settings.",
    "resources:environments",
    false,
    json!({ "type": "object", "properties": {
        "environment": { "type": "string", "description": "The environment's id (env_…)" },
        "protected": { "type": "boolean" },
        "default_placement": placement_schema(),
        "labels": labels_schema(),
        "deploy": ever_one_resources_api::deploy::EnvironmentDeploy::schema()
    }, "required": ["environment"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(environment, deps, cx, input, "environment")),
    |deps, cx, input| to_json(&ops::update_environment(deps, &actor(cx), parse(input)?).await?)
);

action!(
    DeleteEnvironment,
    "resources.environments.delete",
    "Delete a custom environment that holds no resources (built-ins cannot be deleted).",
    "resources:environments",
    true,
    json!({ "type": "object", "properties": {
        "environment": { "type": "string", "description": "The environment's id (env_…)" }
    }, "required": ["environment"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(environment, deps, cx, input, "environment")),
    |deps, cx, input| {
        let (env, git) =
            ops::delete_environment(deps, &actor(cx), required_str(&input, "environment")?).await?;
        Ok(json!({ "deleted": env.id, "name": env.name, "git": to_json(&git)? }))
    }
);

// ── resources ───────────────────────────────────────────────────────────────

action!(
    ListKinds,
    "resources.kinds",
    "List the resource kinds this platform can hold (app, database, …) and what they offer.",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    // Kinds are not objects: whoever may read resources anywhere sees them all.
    filtered,
    |deps, _cx, _input| to_json(&deps.kinds.describe())
);

action!(
    ListResources,
    "resources.list",
    "List a project's resources, optionally by environment, kind or label selector (team=web,tier).",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "environment": { "type": "string", "description": "An environment's name" },
        "kind": { "type": "string" },
        "labels": { "type": "string", "description": "A label selector: key=value terms and bare keys, comma-separated" },
        "deleted": { "type": "boolean", "description": "Deleted resources in their grace period instead" },
        "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
        "ref_key": { "type": "string", "description": "The preview instances of one ref (pr:42, branch:feature/x) instead of base resources" },
        "instances": { "type": "boolean", "description": "Base resources and every preview instance" }
    }, "required": ["project"], "additionalProperties": false }),
    filtered,
    |deps, cx, input| {
        let visible = crate::scope::Visible::of(
            deps,
            &cx.principal,
            cx.workspace,
            "resources:read",
            required_str(&input, "project")?,
        )
        .await?;
        let mut rows = ops::list_resources(deps, &actor(cx), parse(input)?).await?;
        rows.retain(|r| visible.resource(r));
        to_json(&rows)
    }
);

action!(
    GetResource,
    "resources.get",
    "Show one resource by id (res_…): its spec, placement, status and generations.",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| {
        to_json(&ops::get_resource(deps, &actor(cx), required_str(&input, "resource")?).await?)
    }
);

action!(
    CreateResource,
    "resources.create",
    "Create a resource (an app, a database, …) in a project's environment.",
    "resources:write",
    false,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "environment": { "type": "string", "description": "An environment's name" },
        "kind": { "type": "string", "description": "A kind from resources.kinds" },
        "name": { "type": "string", "minLength": 1, "maxLength": 41, "description": "[a-z][a-z0-9-]{0,40}, unique in the environment" },
        "spec": { "type": "object", "description": "The kind's spec (its JSON Schema); references only, never secret values" },
        "placement": placement_schema(),
        "labels": labels_schema(),
        "prevent_destroy": { "type": "boolean" },
        "request_key": crate::request_keys::schema()
    }, "required": ["project", "environment", "kind", "name"], "additionalProperties": false }),
    object(|deps, cx, input| {
        crate::scope::new_resource(
            deps,
            cx.workspace,
            required_str(input, "project")?,
            required_str(input, "environment")?,
            input.get("kind").and_then(Value::as_str),
            input.get("labels"),
        )
        .await
    }),
    |deps, cx, input| to_json(&ops::create_resource(deps, &actor(cx), parse(input)?).await?)
);

action!(
    UpdateResource,
    "resources.update",
    "Change a resource's spec, labels or prevent_destroy (a spec change is a new generation).",
    "resources:write",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "spec": { "type": "object" },
        "labels": labels_schema(),
        "prevent_destroy": { "type": "boolean", "description": "Clearing it needs resources:delete" },
        "expected_generation": { "type": "integer", "minimum": 1 }
    }, "required": ["resource"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| to_json(&ops::update_resource(deps, &actor(cx), parse(input)?).await?)
);

action!(
    MoveResource,
    "resources.move",
    "Change where a resource runs (its placement); data-bearing resources move through their own kind.",
    "resources:write",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "placement": placement_schema()
    }, "required": ["resource", "placement"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| to_json(&ops::move_resource(deps, &actor(cx), parse(input)?).await?)
);

action!(
    CloneResource,
    "resources.clone",
    "Create a copy of a resource's definition in another environment or project (references only, never secret values or data).",
    "resources:write",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "to_environment": { "type": "string", "description": "An environment's name (default: the same)" },
        "to_project": { "type": "string", "description": "A project's slug (default: the same)" },
        "name": { "type": "string", "minLength": 1, "maxLength": 41 },
        "data": { "type": "boolean", "description": "Also ask the kind's owner to copy the data" }
    }, "required": ["resource"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| to_json(&ops::clone_resource(deps, &actor(cx), parse(input)?).await?)
);

action!(
    DeleteResource,
    "resources.delete",
    "Delete a resource: a tombstone you can restore for 7 days, then it is purged.",
    "resources:delete",
    true,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "no_export": { "type": "boolean", "description": "Confirm that a data-bearing resource may be destroyed without an export" },
        "confirm": { "type": "string", "maxLength": 128, "description": "The resource's name, typed again: needed with `no_export` for a kind that holds data" }
    }, "required": ["resource"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| to_json(&ops::delete_resource(deps, &actor(cx), parse(input)?).await?)
);

action!(
    RestoreResource,
    "resources.restore",
    "Bring a deleted resource back, with the same id, within its grace period.",
    "resources:write",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| {
        to_json(&ops::restore_resource(deps, &actor(cx), required_str(&input, "resource")?).await?)
    }
);

// ── releases ────────────────────────────────────────────────────────────────

action!(
    ListReleases,
    "resources.releases.list",
    "List a resource's releases, newest first (immutable: image digests, configuration hash, source).",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| {
        to_json(
            &crate::releases::list_of(deps, &actor(cx), required_str(&input, "resource")?).await?,
        )
    }
);

action!(
    GetRelease,
    "resources.releases.get",
    "Show one release by id (rel_…): its workload, hashes and where it came from.",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "release": { "type": "string", "description": "The release's id (rel_…)" }
    }, "required": ["release"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(release, deps, cx, input, "release")),
    |deps, cx, input| {
        to_json(
            &crate::releases::get_one(deps, &actor(cx), required_str(&input, "release")?).await?,
        )
    }
);

// ── process list ────────────────────────────────────────────────────────────

action!(
    ListProcesses,
    "resources.processes",
    "The resource's processes as its target runs them now (spec 026): per process the replicas asked for and ready, restarts, how it last ended, where it stands, the target's conditions and the release's limits. Reads the target; changes nothing.",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| crate::processes::processes(deps, &actor(cx), parse(input)?).await
);

// ── plan dry run ────────────────────────────────────────────────────────────

action!(
    PlanResource,
    "resources.plan",
    "Dry run: what rolling a resource out would change on its target (per process create / update / replace / delete / no-op, routes, volumes, warnings). Changes nothing and cuts no release.",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "release": { "type": "string", "description": "Plan the rollout of this existing release (rel_…) instead of the spec as it stands" }
    }, "required": ["resource"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(resource, deps, cx, input, "resource")),
    |deps, cx, input| crate::plan::plan(deps, &actor(cx), parse(input)?).await
);

// ── config as code ──────────────────────────────────────────────────────────

action!(
    ImportManifest,
    "resources.import",
    "Import a manifest (ever-app.json, or a Compose file) as a project's resources; with plan, only report per resource create / update (changed paths) / unchanged and what is missing. Creating environments needs resources:environments, prune needs resources:delete.",
    "resources:write",
    // It can create environments and, with `prune`, delete resources: the assistant asks first.
    true,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "manifest": { "type": ["object", "string"], "description": "The document: an App manifest (schema version 1 or 2), or a format's text such as a Compose file" },
        "plan": { "type": "boolean", "description": "Report what would change and write nothing" },
        "prune": { "type": "boolean", "description": "Also delete the manifest's resources the document no longer declares" },
        "confirm": { "type": "boolean", "description": "Confirms prune" },
        "environment": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,30}$", "description": "The environment of a format that names none (a Compose file's stack goes to `production` otherwise); a manifest that names its environments refuses it" }
    }, "required": ["project", "manifest"], "additionalProperties": false }),
    object(|deps, cx, input| scope_of!(project, deps, cx, input, "project")),
    |deps, cx, input| {
        let plan = crate::manifest::import(deps, &actor(cx), parse(input)?).await?;
        crate::manifest::plan_json(&plan)
    }
);

action!(
    ExportManifest,
    "resources.export",
    "Write the manifest (ever-app.json, schema version 2) a project's resources describe.",
    "resources:read",
    false,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "environment": { "type": "string", "description": "One environment's resources only" },
        "manifest": { "type": "string", "description": "Which imported manifest, when there are several" },
        "format": { "type": "string", "description": "The format (default ever-app)" }
    }, "required": ["project"], "additionalProperties": false }),
    filtered,
    |deps, cx, input| {
        let visible = crate::scope::Visible::of(
            deps,
            &cx.principal,
            cx.workspace,
            "resources:read",
            required_str(&input, "project")?,
        )
        .await?;
        crate::manifest::export(deps, &actor(cx), parse(input)?, &visible).await
    }
);

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (the `OpenAPI` document of an unstarted
/// build): running one answers "not started".
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(ListEnvironments(d())),
        Arc::new(GetEnvironment(d())),
        Arc::new(CreateEnvironment(d())),
        Arc::new(UpdateEnvironment(d())),
        Arc::new(DeleteEnvironment(d())),
        Arc::new(ListKinds(d())),
        Arc::new(ListResources(d())),
        Arc::new(GetResource(d())),
        Arc::new(CreateResource(d())),
        Arc::new(UpdateResource(d())),
        Arc::new(MoveResource(d())),
        Arc::new(CloneResource(d())),
        Arc::new(DeleteResource(d())),
        Arc::new(RestoreResource(d())),
        Arc::new(ListReleases(d())),
        Arc::new(GetRelease(d())),
        Arc::new(PlanResource(d())),
        Arc::new(ListProcesses(d())),
        Arc::new(ImportManifest(d())),
        Arc::new(ExportManifest(d())),
    ]
}
